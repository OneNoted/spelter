"""Exercise the provider, registry, recovery and dev launcher on private clusters."""
import base64
import json
import os
import re
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

from local_services import handle_cancellation, run_suite

ROOT = Path(__file__).resolve().parents[1]
APP = ROOT / "examples/links"
NODE = "docker.io/kindest/node@sha256:099e049362a1526b2db71494e1947aae99bd16290d7c895f2b7ea312e3cbfaed"
REGISTRY = "docker.io/library/registry@sha256:478f5cb50b0be69cec368703677c25cfc92f69b47dc35ad0d79f797f461f00d2"
STAGE = "preview"
NAMESPACE = f"links-{STAGE}"


def run(env, *args, cwd=ROOT, **kwargs):
    return subprocess.run(args, cwd=cwd, env=env, check=True, **kwargs)


def output(env, *args, cwd=ROOT):
    return subprocess.check_output(args, cwd=cwd, env=env, text=True).strip()


def runtime(env):
    chosen = env.get("KIND_EXPERIMENTAL_PROVIDER")
    for tool in ([chosen] if chosen else ["docker", "podman"]):
        if tool not in ("docker", "podman"):
            raise SystemExit("Use Docker or Podman for the Kubernetes suite")
        if shutil.which(tool) and subprocess.run(
            [tool, "info"], check=False, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        ).returncode == 0:
            return tool
    raise SystemExit("The Kubernetes suite needs a running Docker or Podman runtime")


def environment(root):
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("KUBERNETES_", "SPELTER_")) or k == "SPELTER_KIND_IMAGE"}
    if sys.platform == "linux":
        bus = Path(f"/run/user/{os.getuid()}/bus")
        if bus.exists():
            env.setdefault("XDG_RUNTIME_DIR", str(bus.parent))
            env.setdefault("DBUS_SESSION_BUS_ADDRESS", f"unix:path={bus}")
    env["KIND_EXPERIMENTAL_PROVIDER"] = runtime(env)
    env.setdefault("SPELTER_KIND_IMAGE", NODE)
    name = "spelter-check-" + secrets.token_hex(6)
    env.update(KUBECONFIG=str(root / "config"), SPELTER_TEST_CLUSTER="kind-" + name,
               SPELTER_KUBE_CONTEXT="kind-" + name, SPELTER_DIR=str(root / "state"))
    return env


@contextmanager
def cluster(env):
    name = env["SPELTER_TEST_CLUSTER"].removeprefix("kind-")
    assert name.startswith("spelter-check-") and name not in output(env, "kind", "get", "clusters").splitlines()
    prefix = []
    if (sys.platform == "linux" and env["KIND_EXPERIMENTAL_PROVIDER"] == "podman"
            and "DBUS_SESSION_BUS_ADDRESS" in env):
        prefix = ["systemd-run", "--user", "--scope", "-p", "Delegate=yes", "--quiet"]
    try:
        run(env, *prefix, "kind", "create", "cluster", "--name", name,
            "--kubeconfig", env["KUBECONFIG"], "--image", env["SPELTER_KIND_IMAGE"], "--wait", "120s")
        assert output(env, "kubectl", "config", "current-context") == env["SPELTER_TEST_CLUSTER"]
        run(env, "kubectl", "wait", "node", "--all", "--for=condition=Ready", "--timeout=120s")
        yield
    finally:
        run(env, "kind", "delete", "cluster", "--name", name, "--kubeconfig", env["KUBECONFIG"])


@contextmanager
def registry(env, root):
    runtime = env["KIND_EXPERIMENTAL_PROVIDER"]
    name = env["SPELTER_TEST_CLUSTER"] + "-registry"
    cert, key = root / "server.crt", root / "server.key"
    run(env, "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1",
        "-keyout", key, "-out", cert, stderr=subprocess.DEVNULL)
    container = output(
        env, runtime, "run", "--name", name, "--detach", "-p", "127.0.0.1::5000",
        "-v", f"{cert}:/tls/server.crt:ro", "-v", f"{key}:/tls/server.key:ro",
        "-e", "REGISTRY_HTTP_TLS_CERTIFICATE=/tls/server.crt",
        "-e", "REGISTRY_HTTP_TLS_KEY=/tls/server.key", REGISTRY,
    )
    try:
        address = output(env, runtime, "port", container, "5000/tcp")
        assert re.fullmatch(r"127\.0\.0\.1:[0-9]+", address)
        # A published port can reset the TLS handshake before the registry
        # starts listening. Retry only this read-only readiness probe.
        run(env, "curl", "--retry", "5", "--retry-all-errors", "--retry-delay", "1",
            "--max-time", "3", "--retry-max-time", "10", "--noproxy", "*",
            "--cacert", cert, "-fsS", "--output", os.devnull, f"https://{address}/v2/")
        yield dict(env, SSL_CERT_FILE=str(cert), SPELTER_TEST_REPOSITORY=address + "/spelter/test")
    finally:
        run(env, runtime, "rm", "--force", container)


@contextmanager
def forward(env, namespace=NAMESPACE, service="gateway"):
    tunnel = subprocess.Popen(
        ["kubectl", "-n", namespace, "port-forward", "--address", "127.0.0.1", f"svc/{service}", ":8080"],
        env=env, text=True, stdout=subprocess.PIPE,
    )
    try:
        ready = re.match(r"Forwarding from (127\.0\.0\.1:[0-9]+)", tunnel.stdout.readline())
        assert ready, f"could not forward {service}"
        yield "http://" + ready.group(1)
    finally:
        tunnel.terminate()
        tunnel.wait(timeout=10)
        tunnel.stdout.close()


def interrupt_after_job(env, command):
    # A real interruption. The database, credentials, image and at least
    # one Job must exist before the process loses its state lock.
    applying = subprocess.Popen(command, env=env, cwd=APP, start_new_session=True)
    try:
        until = time.monotonic() + 180
        while applying.poll() is None and time.monotonic() < until:
            seen = subprocess.run(
                ["kubectl", "-n", NAMESPACE, "get", "jobs", "-o", "name"],
                check=False, env=env, text=True, capture_output=True, timeout=10,
            )
            if "job.batch/migrate-" in seen.stdout:
                os.killpg(applying.pid, signal.SIGKILL)
                assert applying.wait(timeout=10) == -signal.SIGKILL
                print("Killed apply after the migration was submitted", flush=True)
                return
            time.sleep(0.1)
        raise AssertionError("never observed the migration during apply")
    finally:
        if applying.poll() is None:
            os.killpg(applying.pid, signal.SIGKILL)
            applying.wait(timeout=10)


def restricted_host(env, root, examples):
    """Only public text crosses into a separate, least-privilege process."""
    assert env["SPELTER_TEST_CLUSTER"].startswith("kind-spelter-")
    assert output(env, "kubectl", "config", "current-context") == env["SPELTER_TEST_CLUSTER"]
    ns = "publishing"
    admin = ["kubectl", "-n", ns]
    run(env, "kubectl", "create", "namespace", ns)
    try:
        # Never pass the administrator kubeconfig to the publisher. Only the
        # fixture creates and removes the namespace and access policy.
        run(env, *admin, "create", "serviceaccount", "publisher")
        run(env, *admin, "create", "role", "publisher", "--verb=create,get,patch", "--resource=configmaps")
        run(env, *admin, "create", "rolebinding", "publisher", "--role=publisher", "--serviceaccount=publishing:publisher")
        server = json.loads(output(env, "kubectl", "config", "view", "--minify", "--raw",
                                   "-o", "jsonpath={.clusters[0].cluster}"))
        token = output(env, *admin, "create", "token", "publisher", "--duration=10m")
        config = root / "publishing.config"
        config.write_text(json.dumps({
            "apiVersion": "v1", "kind": "Config", "current-context": "publisher",
            "clusters": [{"name": "local", "cluster": server}],
            "contexts": [{"name": "publisher", "context": {"cluster": "local", "user": "publisher"}}],
            "users": [{"name": "publisher", "user": {"token": token}}],
        }))
        config.chmod(0o600)
        policy = root / "publisher.json"
        policy.write_text(json.dumps({"context": "publisher", "kubeconfig": str(config),
                                      "state": str(root / "restricted"), "stage": "preview"}))
        for verb, kind in [("get", "secrets"), ("delete", "configmaps"), ("create", "deployments")]:
            status = subprocess.run([*admin, "auth", "can-i", verb, kind], check=False, text=True,
                                    env=dict(env, KUBECONFIG=str(config)), capture_output=True)
            assert status.returncode == 1 and status.stdout.strip() == "no"

        def request(title):
            # No inherited environment or shared working directory. Real
            # installations use separate author and publisher machines.
            with tempfile.TemporaryDirectory(prefix="spelter-author-") as work:
                return json.loads(output({"PAGE_TITLE": title}, examples / "settings",
                                         "document", "--closed", "--stage", "preview", cwd=work))

        trusted = {k: env[k] for k in ("PATH", "HOME", "ELAN_HOME") if k in env}
        host = root / "executor"
        shutil.copyfile(examples / "settings_host", host)
        host.chmod(0o700)

        def invoke(doc, digest=None, reject=False):
            args = [host, "apply", policy, digest] if digest else [host, "plan", policy]
            proc = subprocess.run(args, check=False, cwd=root, env=trusted, text=True, capture_output=True,
                                  input=json.dumps(doc), timeout=40)
            assert token not in proc.stdout and token not in proc.stderr
            if reject:
                assert proc.returncode != 0 and not proc.stdout, "accepted an out-of-policy request"
                return
            assert proc.returncode == 0, proc.stderr[-1000:]
            return json.loads(proc.stdout)

        for path, value in [
            (["kind"], "Secret"), (["metadata", "namespace"], "default"),
            (["metadata", "name"], "other"), (["metadata", "annotations"], {"extra": "denied"}),
            (["data", "other"], "unapproved"), (["data", "title"], {"$secret": "UNKNOWN"}),
        ]:
            doc = request("Hello")
            target = doc["resources"][0]["props"]["manifest"]
            for key in path[:-1]:
                target = target[key]
            target[path[-1]] = value
            invoke(doc, reject=True)
        for key, value in [("adopt", True), ("retain", True), ("provider", "other")]:
            doc = request("Hello")
            doc["resources"][0][key] = value
            invoke(doc, reject=True)
        assert not output(env, *admin, "get", "configmap", "page", "--ignore-not-found", "-o", "name")

        def permit(verbs):
            run(env, *admin, "patch", "role", "publisher", "--type=json", "-p",
                json.dumps([{"op": "replace", "path": "/rules/0/verbs", "value": sorted(verbs)}]))

        verbs = {"create", "get", "patch"}
        previous = None
        for title in ["Hello", "A different title"]:
            for denied in (["get", "create"] if previous is None else ["patch"]):
                permit(verbs - {denied})
                invoke(request(title), reject=True)
                page = output(env, *admin, "get", "configmap", "page", "--ignore-not-found", "-o", "jsonpath={.data.title}")
                assert page == (previous or "")
            permit(verbs)
            saved = invoke(request(title))
            assert saved["review"]["changes"][0]["action"] == ("create" if previous is None else "update")
            invoke(saved, "0" * 64, reject=True)
            if previous is not None:
                assert output(env, *admin, "get", "configmap", "page", "-o", "jsonpath={.data.title}") == previous
            receipt = invoke(saved, saved["sha256"])
            assert len(receipt["effects"]) == 1
            assert not invoke(saved, saved["sha256"])["effects"]
            assert output(env, *admin, "get", "configmap", "page", "-o", "jsonpath={.data.title}") == title
            previous = title
        print("Restricted host created and updated only the approved page with a namespace role.", flush=True)
    finally:
        run(env, "kubectl", "delete", "namespace", ns)


def check_identity(env, binary):
    selected = env["SPELTER_KUBE_CONTEXT"]
    probe = [binary, "auth", "status", "kubernetes", "--backend", "unused"]
    stale = dict(env, SPELTER_KUBE_CONTEXT="missing", SPELTER_PROFILE="missing")
    metadata = json.loads(output(stale, binary, "providers", cwd=APP))
    assert "KUBECONFIG" in metadata["auth"]["kubernetes"]["environment"]
    identity = json.loads(output(stale, *probe, "--profile", selected, cwd=APP))
    assert identity["provider"] == "kubernetes"
    assert identity["principal"] == output(env, "kubectl", "auth", "whoami", "-o",
                                            "jsonpath={.status.userInfo.username}")
    assert identity == json.loads(output(env, *probe, cwd=APP))
    for command in [probe, [binary, "plan", "--stage", STAGE]]:
        rejected = subprocess.run([*command, "--profile", "missing"], check=False, cwd=APP, env=env,
                                  text=True, capture_output=True)
        assert rejected.returncode and "kubernetes" in rejected.stderr.lower(), rejected.stderr
    return identity["destination"]


def links(env, root, binary):
    plan = root / "links.plan"
    policy = root / "policy.json"
    receipt = root / "receipt.json"
    args = [binary, "--stage", STAGE]

    def read(*command):
        return json.loads(output(env, *args, *command, "--json", cwd=APP))

    destination = check_identity(env, binary)
    review = read("plan", "--out", plan)
    assert destination.startswith("kubernetes://")
    assert {item["destination"] for item in review["changes"]} == {destination}
    digest = review["approval"]
    graph = read("graph", "--plan", plan)
    assert graph["resolved"] and len(graph["nodes"]) == len(review["effects"])
    assert not any(n["unpinned"] for n in graph["nodes"].values())
    assert all(n["sources"] for n in graph["nodes"].values())
    explained = read("explain", "management/Service", "--field", "name", "--plan", plan)
    assert "gateway" in explained["affected"]
    grants = read("permissions", plan)
    def mounted(workload):
        access = grants["resources"][workload]["access"]["additional"]
        return {var["valueFrom"]["secretKeyRef"]["name"] for var in access["containers"][0].get("env", [])
                if "secretKeyRef" in var["valueFrom"]}

    assert mounted("gateway") == set()
    assert mounted("redirect") == {"postgres-reader", "cache-auth", "events-publisher"}
    assert mounted("analytics") == {"postgres-analytics", "events-consumer"}
    assert mounted("management") == {"postgres-writer", "editor"}
    policy.write_text(json.dumps(grants))
    check = ["--expect", digest, "--policy", policy, "--proof"]
    verified = read("verify", plan, *check)
    assert verified["proof"] and verified["policy_verdict"]["authorized"]
    del grants["resources"]["management"]["access"]["bindings"]["token"]
    del grants["resources"]["analytics"]["access"]["additional"]["containers"]
    denied = root / "deny.json"
    denied.write_text(json.dumps(grants))
    refused = subprocess.run([*args, "apply", plan, "--expect", digest, "--policy", denied, "--json"],
                             check=False, cwd=APP, env=env, text=True, capture_output=True)
    assert refused.returncode and "management" in refused.stderr
    verdict = json.loads(refused.stdout)["policy_verdict"]
    assert not verdict["authorized"] and verdict["resources"] == {
        "management": [{"reason": "binding", "field": "token"}],
        "analytics": [{"reason": "provider_access"}],
    }
    assert not output(env, "kubectl", "get", "namespace", NAMESPACE, "--ignore-not-found", "-o", "name")

    # A missing approved executable must block even the namespace create.
    images = Path(env["SPELTER_DIR"]) / "images"
    withheld = root / "withheld"
    images.rename(withheld)
    try:
        # A scoped permission review of the gateway account should not build
        # an executable, touch the other services or need their credentials.
        account = root / "account.plan"
        scoped = read("plan", "--include", "gateway/Account", "--out", account)
        assert scoped["partial"]
        assert {c["id"] for c in scoped["changes"]} == {"Namespace", "gateway/Account"}
        approved = read("verify", account, "--expect", scoped["approval"], "--policy", policy, "--proof")
        assert approved["partial"] and approved["proof"] and approved["policy_verdict"]["authorized"]
        assert not images.exists(), "scoped review rebuilt an unselected image"
        print("Verified a two-resource Links approval without building the image.", flush=True)

        missing = subprocess.run([*args, "apply", plan, *check], check=False, cwd=APP, env=env,
                                 text=True, capture_output=True)
        assert missing.returncode and "expected an artifact file" in missing.stderr, missing.stderr
        assert not json.loads(output(env, *args, "state", "export", cwd=APP))["rows"]
        assert not output(env, "kubectl", "get", "namespace", NAMESPACE, "--ignore-not-found", "-o", "name")
    finally:
        withheld.rename(images)

    interrupt_after_job(env, [*args, "apply", plan, *check])
    resumed = read("apply", plan, *check, "--receipt", receipt)
    assert 0 < len(resumed["effects"]) < len(review["effects"])
    verified = read("verify", plan, *check, "--receipt", receipt)
    assert verified["observed"] == len(resumed["effects"])
    assert verified["previous"] == len(resumed["previous"])
    assert verified["observed"] + verified["previous"] == len(review["effects"])
    assert {e["id"] for e in resumed["previous"]}.isdisjoint(e["id"] for e in resumed["effects"])
    complete = read("apply", plan, *check)
    assert not complete["effects"] and len(complete["previous"]) == len(review["effects"])
    assert set(read("drift")["resources"].values()) == {"unchanged"}
    before = time.monotonic()
    assert all(c["action"] == "noop" for c in read("plan")["changes"])
    print(f"Links converged after {len(resumed['effects'])} remaining operations. "
          f"Warm no-op plan {time.monotonic() - before:.2f} s", flush=True)
    with forward(env) as url:
        run(dict(env, SPELTER_URL=url, SPELTER_KUBE_NAMESPACE=NAMESPACE, SPELTER_TEST_RECOVERY="1"),
            sys.executable, ROOT / "scripts/test_links.py")

    logs = read("logs", "--resource", "management,redirect",
                "--resource", "migrate", "--since", "1h")
    assert {line["id"] for line in logs} == {"management", "redirect", "migrate"}
    assert all("/" in line["source"] for line in logs)
    assert any(line["message"] == "link created" for line in logs)
    assert any(line["message"] == "migration committed" for line in logs)
    latest = read("logs", "-r", "redirect", "--limit", "1")
    assert len(latest) == 1 and latest[0]["id"] == "redirect"
    followed = run(env, *args, "logs", "--tail", "-r", "analytics", "--since", "1h",
                   "--limit", "1", "--json", cwd=APP, timeout=30, stdout=subprocess.PIPE)
    assert json.loads(followed.stdout)["id"] == "analytics"
    print("Verified log selection, controller ownership, history and bounded tail on Links.", flush=True)

    # Check evidence against the actual test keys without printing their contents.
    secrets = [n["target"].rsplit("/", 1)[-1] for n in graph["nodes"].values()
               if n["kind"] == "Kubernetes.RandomSecret"]
    assert sorted(secrets) == ["cache-auth", "editor", "events-consumer", "events-publisher",
                               "postgres-analytics",
                               "postgres-cleanup", "postgres-migrator", "postgres-reader", "postgres-writer"]
    evidence = [plan.read_bytes(), receipt.read_bytes(), policy.read_bytes(), json.dumps(graph).encode(),
                output(env, *args, "state", "export", cwd=APP).encode()]
    assert len(json.loads(evidence[-1])["rows"]) == len(graph["nodes"])
    for name in secrets:
        material = json.loads(output(env, "kubectl", "-n", NAMESPACE, "get", "secret", name, "-o", "json"))
        assert material["immutable"] and len(material["data"]) == 1
        for encoded in material["data"].values():
            assert all(base64.b64decode(encoded) not in item and encoded.encode() not in item for item in evidence)
    remove = root / "remove.plan"
    removal = read("plan", "--destroy", "--out", remove)
    teardown = ["apply", remove, "--expect", removal["approval"], "--proof"]
    image = next(c for c in removal["changes"] if c["id"] == "links-image")
    assert image["action"] == "forget" and image["removals"][0]["disposition"] == "retain"
    gone = read(*teardown)["effects"]
    assert len(gone) == len(graph["nodes"]) - 1
    assert {e["id"] for e in gone} == set(graph["nodes"]) - {"links-image"}
    assert all(e["action"] == "delete" for e in gone)
    assert not read(*teardown)["effects"]
    assert not output(env, "kubectl", "get", "namespace", NAMESPACE, "--ignore-not-found", "-o", "name")
    assert not json.loads(output(env, *args, "state", "export", cwd=APP))["rows"]
    print("No credential bytes in evidence. Teardown left no namespace or state rows.", flush=True)


def starter(env, root):
    """Use only the installed launcher and the SDK it bundles."""
    name = "hello-web"
    run(env, "cargo", "spelter", "new", "kubernetes", name, "--sdk", "bundled", cwd=root)
    app = root / name
    source = app / "src/main.rs"
    assert (app / "Cargo.lock").is_file() and not (app / "spelter.rs").exists()
    assert [f.name for f in (app / "src").iterdir()] == ["main.rs"]

    def read(*command):
        return json.loads(output(env, "cargo", "spelter", "--stage", STAGE, *command, "--json", cwd=app))

    graph = read("graph")
    assert set(graph["nodes"]) == {"Namespace", "hello-web-image", "page", "web",
                                   "web/Account", "web/Service"}
    assert "web" in read("explain", "page")["affected"]
    document = json.loads(output(env, "cargo", "spelter", "document", "--closed", "--stage", STAGE, cwd=app))
    image, = [r for r in document["resources"] if r["id"] == "hello-web-image"]
    assert re.search(r"@sha256:[0-9a-f]{64}$", image["props"]["reference"]), image["props"].keys()
    entry = root / "start.plan"
    planned = read("plan", "--out", entry)
    namespace = next(c["target"].split("/")[-1] for c in planned["changes"] if c["id"] == "Namespace")
    assert namespace.startswith("hello-web-preview-")
    assert len(read("apply", entry, "--expect", planned["approval"])["effects"]) == 6

    def check(message):
        with forward(env, namespace, "web") as url:
            assert output(env, "curl", "--noproxy", "*", "--max-time", "5", "-fsS", url) == message

    check("Hello from hello-web!")
    original = source.read_text()
    source.write_text(original.replace("Hello from hello-web!", "Updated greeting"))
    # The program is in the image too, so the edit also rebuilds it.
    changes = {c["id"] for c in read("plan")["changes"] if c["action"] != "noop"}
    assert changes == {"web", "page", "hello-web-image"}, changes

    # First change only the ConfigMap. The running process reads the greeting
    # once at startup, so the endpoint should keep serving the old value.
    scoped = root / "page.plan"
    page = read("plan", "--include", "page", "--out", scoped)
    assert page["partial"] and {c["id"] for c in page["changes"]} == {"Namespace", "page"}
    assert [e["id"] for e in page["effects"]] == ["page"]
    grants = read("permissions", scoped)
    assert set(grants["resources"]) == {"Namespace", "page"}
    policy = root / "page-policy.json"
    policy.write_text(json.dumps(grants))
    del grants["resources"]["page"]
    denied = root / "deny-page.json"
    denied.write_text(json.dumps(grants))
    receipt = root / "page-receipt.json"
    version = ["kubectl", "-n", namespace, "get", "configmap", "page", "-o", "jsonpath={.metadata.resourceVersion}"]
    before = output(env, *version)
    check_page = ["--expect", page["approval"], "--proof", "--receipt", receipt]
    refused = subprocess.run(["cargo", "spelter", "--stage", STAGE, "apply", scoped, *check_page,
                              "--policy", denied, "--json"], cwd=app, env=env, text=True, capture_output=True)
    assert refused.returncode, "partial apply accepted a policy that omits its only write"
    verdict = json.loads(refused.stdout)["policy_verdict"]
    assert not verdict["authorized"] and verdict["resources"] == {"page": [{"reason": "missing_resource"}]}
    assert not receipt.exists()
    assert before and output(env, *version) == before
    print("A denied partial policy left the ConfigMap revision unchanged.", flush=True)

    record = read("apply", scoped, *check_page, "--policy", policy)
    assert [e["id"] for e in record["effects"]] == ["page"]
    verified = read("verify", scoped, *check_page, "--policy", policy)
    assert verified["partial"] and verified["proof"] and verified["observed"] == 1
    assert verified["policy_verdict"]["authorized"] and output(env, *version) != before
    assert output(env, "kubectl", "-n", namespace, "get", "configmap", "page",
                  "-o", "jsonpath={.data.greeting}") == "Updated greeting"
    check("Hello from hello-web!")
    remaining = {c["id"] for c in read("plan")["changes"] if c["action"] != "noop"}
    assert remaining == {"web", "hello-web-image"}, remaining
    print("A partial approval updated the selected ConfigMap and left the running service alone.", flush=True)

    run(env, "cargo", "spelter", "deploy", "--stage", STAGE, "--yes", cwd=app)
    check("Updated greeting")
    assert all(c["action"] == "noop" for c in read("plan")["changes"])

    # A dev session deploys into its cluster and destroys what it deployed,
    # so it reuses only a cluster made for that. This one was made by the
    # test: the session refuses it and leaves what is deployed alone.
    made_here = env["SPELTER_TEST_CLUSTER"].removeprefix("kind-")
    refused = subprocess.run(["cargo", "spelter", "dev", "--stage", STAGE], cwd=app,
                             env=dict(env, SPELTER_DEV_CLUSTER=made_here),
                             text=True, capture_output=True, timeout=900)
    assert refused.returncode and "was not made by cargo spelter dev" in refused.stderr, refused.stderr[-2000:]
    assert output(env, "kubectl", "get", "namespace", namespace, "--ignore-not-found", "-o", "name")
    check("Updated greeting")
    print("A dev session refused to reuse a cluster it did not make.", flush=True)
    run(env, "cargo", "spelter", "destroy", "--stage", STAGE, "--yes", cwd=app)
    assert not output(env, "kubectl", "get", "namespace", namespace, "--ignore-not-found", "-o", "name")
    print("The bundled starter served its initial and edited greeting and tore down cleanly.", flush=True)


def contexts(env, root):
    peer_dir = root / "peer"
    peer_dir.mkdir()
    peer = environment(peer_dir)
    with cluster(peer):
        both = dict(env, SPELTER_TEST_PEER=peer["SPELTER_TEST_CLUSTER"],
                    SPELTER_TEST_PEER_CONFIG=peer["KUBECONFIG"])
        run(both, "cargo", "test", "--locked", "-p", "spelter-kubernetes",
            "--test", "contexts", "--", "--ignored")


def check(root):
    env = environment(root)
    for tool in ["kind", "kubectl", "helm", "skopeo", "lean", "openssl", "curl"]:
        if not shutil.which(tool):
            raise SystemExit(f"scripts/check kubernetes needs {tool} on PATH")
    target = Path(json.loads(output(env, "cargo", "metadata", "--locked", "--format-version=1",
                                    "--no-deps"))["target_directory"])
    run(env, "cargo", "build", "--locked", "-p", "links", "-p", "cargo-spelter", "--bins")
    env["PATH"] = str(target / "debug") + os.pathsep + env["PATH"]
    # Another dependency can enable ring in the same process as AWS-LC.
    # This combination used to panic while opening the Kubernetes client.
    run(env, "cargo", "build", "--locked", "-p", "spelter-kubernetes",
        "--examples", "--features", "kube/ring")
    with cluster(env):
        contexts(env, root)
        restricted_host(env, root, target / "debug/examples")
        test = ["cargo", "test", "--locked", "-p", "spelter-kubernetes", "--test"]
        run(env, *test, "cluster", "--", "--ignored")
        # The guarantee itself: every object by UID before and after each
        # scenario, eight at a time, then the whole cluster.
        started = time.monotonic()
        run(env, *test, "guarantee", "--", "--ignored", "--nocapture")
        print(f"The guarantee held in every scenario ({time.monotonic() - started:.0f} s).", flush=True)
        # Alone: while its API service is down, every plan on the cluster
        # that deletes a namespaced object could not look into it.
        run(env, *test, "unavailable", "--", "--ignored")
        with registry(env, root) as publishing:
            run(publishing, *test, "registry", "--", "--ignored")
        with tempfile.TemporaryDirectory(prefix="starter-", dir=root) as work:
            starter(env, Path(work))
        links(env, root, target / "debug/links")
        run(env, *test, "deletion_checks", "--", "--ignored", "--test-threads=1")
    run_suite([sys.executable, ROOT / "scripts/test_links_reload.py"], cwd=ROOT, env=env)


if __name__ == "__main__":
    handle_cancellation()
    with tempfile.TemporaryDirectory(prefix="spelter-kube-check-") as directory:
        check(Path(directory))
