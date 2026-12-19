"""Check CLI dispatch with a private home, synthetic context and stand-in tools."""
import json
import os
import secrets
import signal
import socket
from pathlib import Path
import subprocess
import tempfile


def check(root):
    env = {"STATE_PASSPHRASE": secrets.token_urlsafe(32),
           "HOME": str(root), "PATH": str(root), "APP_SECRET": "not-for-tools",
           "AWS_SECRET_ACCESS_KEY": "not-for-tools", "KUBECONFIG": str(root / "config")}
    target = Path(os.environ.get("CARGO_TARGET_DIR", "target")).resolve() / "debug"
    marker = root / "invoked"
    for name in ("aws", "wrangler"):
        command = root / name
        command.write_text("""#!/bin/sh
set -eu
test -z "${AWS_SECRET_ACCESS_KEY:-}${APP_SECRET:-}${STATE_PASSPHRASE:-}${KUBECONFIG:-}" || exit 13
printf '%s\\n' "$@" > "$HOME/invoked"
if [ "$1" = configure ]; then printf 'testing\\ndev\\n'; fi
""")
        command.chmod(0o700)

    def run(app, *args, ok=True, **extra):
        marker.unlink(missing_ok=True)
        variables = {k: v for k, v in (env | extra).items() if v is not None}
        result = subprocess.run([target / app, *args], cwd=root, env=variables,
                                timeout=10, capture_output=True, text=True)
        assert (result.returncode == 0) == ok, (args, result.stderr)
        assert "not-for-tools" not in result.stdout + result.stderr
        return result.stdout if ok else result.stderr

    for value in (None, ""):
        error = run("notes", "plan", ok=False, STATE_PASSPHRASE=value)
        assert "could not read secret STATE_PASSPHRASE. Export it or add it to .env" in error, error

    for args, region in [(["plan"], "eu-north-1"), (["deploy", "--yes"], None)]:
        error = run("notes", *args, ok=False, AWS_REGION=region, AWS_EC2_METADATA_DISABLED="true",
                    AWS_ENDPOINT_URL="http://127.0.0.1:1", NOTES_WRITE_TOKEN="test")
        assert "Check the selected AWS profile and region" in error and "no credentials found" not in error, error

    with socket.create_server(("127.0.0.1", 0)) as local:
        local.settimeout(10)
        pending = dict(env, NOTES_WRITE_TOKEN="test", AWS_REGION="eu-north-1", AWS_ACCESS_KEY_ID="test",
                       AWS_ENDPOINT_URL=f"http://127.0.0.1:{local.getsockname()[1]}")
        with subprocess.Popen([target / "notes", "deploy", "--yes"], cwd=root, env=pending,
                              stderr=subprocess.PIPE, text=True) as deploy:
            try:
                with local.accept()[0]:
                    deploy.send_signal(signal.SIGINT)
                    error = deploy.communicate(timeout=10)[1]
                assert deploy.returncode == 130 and "Repeat the same deploy" in error, error
            finally:
                deploy.kill()

    metadata = json.loads(run("notes", "providers"))
    assert metadata["auth"]["aws"]["profiles"] and metadata["auth"]["aws"]["login"]
    assert not marker.exists()
    listed = run("notes", "auth", "profiles", "aws", "--profile", "testing", AWS_PROFILE="dev")
    assert json.loads(listed) == {"provider": "aws", "selected": "testing", "names": ["dev", "testing"]}
    assert marker.read_text().splitlines() == ["configure", "list-profiles"]
    run("notes", "auth", "login", "aws", ok=False)
    assert not marker.exists()
    run("notes", "auth", "login", "aws", "--profile", "dev", "--scope", "unused", ok=False)
    assert not marker.exists()
    run("notes", "auth", "login", "aws", "--profile", "testing")
    assert marker.read_text().splitlines() == ["sso", "login", "--profile", "testing"]

    for args, extra in [
        ([], {}),
        (["--scope=--help"], {}),
        (["--scope", "account:read"], {"CLOUDFLARE_API_TOKEN": "not-for-tools"}),
        (["--scope", "account:read", "--profile", "test"], {}),
    ]:
        run("triage", "auth", "login", "cloudflare", *args, ok=False, **extra)
        assert not marker.exists()
    run("triage", "auth", "login", "cloudflare", "--scope", "account:read", "--scope", "workers:write")
    assert marker.read_text().splitlines() == ["login", "--scopes", "account:read", "workers:write"]
    (root / "wrangler").unlink()
    error = run("triage", "auth", "login", "cloudflare", "--scope", "account:read", ok=False)
    assert "npm install -g wrangler@4" in error, error
    error = run("links", "dev", "--port", "0", ok=False)
    assert "Install kind" in error and "removing the disposable cluster" not in error, error
    (root / "config").write_text(json.dumps({
        "kind": "Config", "apiVersion": "v1", "current-context": "unselected",
        "contexts": [{"name": "dev", "context": {"cluster": "test", "user": "exec"}}],
        "users": [{"name": "exec", "user": {"exec": {"command": "aws", "args": ["never"]}}}],
    }))
    contexts = run("links", "auth", "profiles", "kubernetes", SPELTER_KUBE_CONTEXT="dev")
    assert json.loads(contexts) == {"provider": "kubernetes", "selected": "dev", "names": ["dev"]}
    assert not marker.exists()
    run("links", "auth", "login", "kubernetes", ok=False)
    assert not marker.exists()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        check(Path(directory))
    print("Native profile discovery and login handoffs passed with local fixtures.")
