"""Exercise a new Workers AI project with no account, token or remote inference."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request

from local_services import handle_cancellation

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "crates/spelter-worker/tests/fixtures"


def workerd_binding(name, binding):
    # Match the clients used by Miniflare. Replace only the remote services
    # with a local WorkerEntrypoint in the test module.
    kind = binding["type"]
    if kind == "ai_search":
        return f'(name = {json.dumps(name)}, service = .backend)'
    assert kind in ("ai", "vectorize")
    inner = ['(name = "fetcher", service = .backend)']
    if kind == "vectorize":
        inner.extend([f'(name = "indexId", text = {json.dumps(binding["index_name"])})',
                      '(name = "indexVersion", text = "v2")', '(name = "useNdJson", json = "true")'])
    return (f'(name = {json.dumps(name)}, wrapped = (moduleName = "cloudflare-internal:{kind}-api", '
            f'innerBindings = [{", ".join(inner)}]))')


def verify_release(app, env, folder, harness):
    # Load both modules directly from the release. Keep the harness separate
    # so the deployable directory stays byte-for-byte identical.
    release = app / folder
    site = json.loads((release / "release.json").read_text())["site"]
    assert {p.name for p in (release / "modules").iterdir()} == {"index.js", "index_bg.wasm"}
    bindings = [workerd_binding(name, binding) for name, binding in site["bindings"].items()]
    shutil.copyfile(FIXTURES / harness, app / "check.mjs")
    (app / "config.capnp").write_text(f"""
using Workerd = import "/workerd/workerd.capnp";
const backend :Workerd.ServiceDesignator = (name = "roundtrip", entrypoint = "Backend");
const config :Workerd.Config = (
  services = [(name = "roundtrip", worker = (
    compatibilityDate = {json.dumps(site["compatibility_date"])},
    globalOutbound = "closed",
    bindings = [{", ".join(bindings)}],
    modules = [
      (name = "check.mjs", esModule = embed "check.mjs"),
      (name = "index.js", esModule = embed "{folder}/modules/index.js"),
      (name = "index_bg.wasm", wasm = embed "{folder}/modules/index_bg.wasm"),
    ],
  )), (name = "closed", network = (allow = []))],
);
""")
    subprocess.run(["workerd", "test", "config.capnp"], cwd=app, env=env, check=True, timeout=30)
    return site


def probe(phase):
    http = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def post(message):
        try:
            with http.open(os.environ["SPELTER_URL"], message.encode(), timeout=10) as res:
                return res.status, res.read()
        except urllib.error.HTTPError as error:
            return error.code, error.read()

    if phase == "sample":
        assert post("I need a receipt") == (200, b"billing")
        assert post("The app crashed") == (200, b"bug")
        assert post("How do I get started?") == (200, b"question")
        assert post("")[0] == 400
        assert post("unknown input")[0] >= 500, "an unrecorded input received a reply"
    elif phase == "invalid":
        assert post("I need a receipt")[0] >= 500, "an undeclared choice was accepted"
    elif phase == "empty":
        assert post("I need a receipt")[0] >= 500, "a missing fixture used a live binding"
    elif phase == "models":
        assert post("test") == (200, b"ok")
    else:
        raise ValueError(phase)


def check(base):
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("SPELTER_", "CLOUDFLARE_", "CF_", "CARGO_TARGET_", "CARGO_BUILD_BUILD_DIR"))}
    env.update(CARGO_NET_OFFLINE="true", CARGO_PROFILE_DEV_DEBUG="0")
    cli = ROOT / "target/debug/cargo-spelter"
    app = base / "support-desk"
    subprocess.run([cli, "new", "worker", app.name, "--ai", "--sdk", "bundled"],
                   cwd=base, env=env, check=True)

    def run(*args, expect_success=True):
        result = subprocess.run([cli, *args], env=env, cwd=app,
                                capture_output=True, timeout=360)
        if (result.returncode == 0) != expect_success:
            raise SystemExit(f"{args} returned {result.returncode} (expected success={expect_success})\n"
                             + result.stderr.decode(errors="replace")[-3500:])
        if args[0] == "dev":
            assert b"Unable to fetch the `Request.cf` object" not in result.stderr
        return result.stdout if expect_success else result.stderr

    def serve(phase):
        run("dev", "--", sys.executable, Path(__file__).resolve(), phase)

    subprocess.run(["cargo", "fmt", "--all", "--", "--check"], cwd=app, env=env, check=True)
    # Start with dev so both the native and Wasm targets are cold.
    serve("sample")
    # A host-only cargo check skips handler bodies guarded by target_arch.
    handler = app / "src/lib.rs"
    original = handler.read_text()
    handler.write_text(original + '\n#[cfg(target_arch="wasm32")] fn bad() -> u32 { "source-marker" }\n')
    failure = run("check", "--json", expect_success=False)
    assert b"source-marker" not in failure
    diagnostics = [json.loads(line).get("compiler", {}) for line in failure.splitlines()]
    assert any(d.get("code") == "E0308" and d["target"] == "wasm32-unknown-unknown"
               and d["positions"][0]["file"] == "src/lib.rs" for d in diagnostics)
    handler.write_text(original)
    assert json.loads(run("check", "--json"))["checked"] == ["host", "wasm32-unknown-unknown"]
    graph = json.loads(run("permissions", "--stage", "prod", "--json"))
    assert list(graph["resources"]) == ["Site"]
    assert graph["resources"]["Site"]["access"]["additional"] == {"resources": {"AI": {"type": "ai"}}}
    assert graph["stack"] == app.name
    config, = json.loads(run("dev", "--prepare"))
    assert not list(Path(config).parent.rglob("cf.json")), "Wrangler fetched Request.cf"
    generated = json.loads(Path(config).read_text())
    assert "ai" not in generated and "AI" not in generated["vars"]
    fixture = app / "ai.fixtures.json"
    wrong = json.loads(fixture.read_text())
    wrong["calls"][0]["output"]["answers"]["result"]["choice"] = "undeclared"
    fixture.write_text(json.dumps(wrong))
    serve("invalid")
    fixture.unlink()
    serve("empty")
    fixture.write_text("SPELTER_INVALID_LOCAL_FIXTURE_SENTINEL")
    run("dev", "--prepare", expect_success=False)
    # The release build must ignore even a malformed local fixture.
    run("build", "--stage", "prod", "--out", "release")
    release = app / "release"
    site = verify_release(app, env, "release", "release.mjs")
    assert site["bindings"] == {"AI": {"type": "ai"}}
    assert site["domain"] is None
    for path in release.rglob("*"):
        if path.is_file():
            contents = path.read_bytes()
            for marker in (b"ai.fixtures.json", b"The app crashed", b"SPELTER_AI_FIXTURES",
                           b"SPELTER_INVALID_LOCAL_FIXTURE_SENTINEL"):
                assert marker not in contents, (marker, path)
    messages = [{"role": "system", "content": "Answer briefly."},
                {"role": "user", "content": "Hi"}]
    search_options = {"retrieval": {"max_num_results": 2}}
    chunk = {"id": "entry", "type": "text", "score": .9, "text": "You have 30 days.",
             "item": {"key": "returns.md"}}
    fixture.write_text(json.dumps({
        "calls": [
            {"model": "embed", "gateway": "demo", "input": {"text": ["hi"]},
             "output": {"data": [[1.0, 0.25]]}},
            {"model": "embed", "input": {"text": ["hi", "bye"]},
             "output": {"data": [[1, 0], [0, 1]]}},
            {"model": "embed", "input": {"text": ["bad", "batch"]},
             "output": {"data": [[1, 0], [0]]}},
            {"model": "chat", "input": {"messages": messages, "stream": False},
             "output": {"response": "hello"}},
            {"model": "chat", "gateway": "demo", "input": {"messages": messages, "stream": True},
             "bytes": list(b"data: hello\n\ndata: [DONE]\n\n")},
            {"model": "other", "input": {"prompt": "Hello"}, "output": {"response": "world"}},
            {"model": "binary", "input": "hi", "bytes": [0, 128, 255]},
            {"model": "denied", "input": "hi", "error": "quota exceeded"},
        ],
        "models": [{"id": "1", "name": "embed", "description": "local"}],
        "searches": {"HELP": [
            {"method": "info", "output": {"id": "help-center", "type": "r2", "paused": False}},
            {"method": "stats", "output": {"completed": 21, "error": 2, "queued": 0}},
            {"method": "search", "input": {"query": "returns", "ai_search_options": search_options},
             "output": {"search_query": "return policy", "chunks": [chunk]}},
            {"method": "search", "input": {"query": "invalid score", "ai_search_options": search_options},
             "output": {"search_query": "bad", "chunks": [dict(chunk, score=2)]}},
            {"method": "chatCompletions", "input": {"messages": messages, "stream": False},
             "output": {"chunks": [chunk], "choices": [{"message": {"role": "assistant", "content": "30 days."}}]}},
            {"method": "chatCompletions", "input": {"messages": messages, "stream": True},
             "bytes": list(b"data: 30 days.\n\n")},
        ]},
        "indexes": {"DOCS": {"dimensions": 2, "vectors": [
            {"id": "unrelated", "values": [0.1, 1.0]},
            {"id": "billing", "values": [1.0, 0.1], "metadata": {"slug": "receipt"}},
        ]}},
    }))
    public = app / "public"
    public.mkdir()
    (public / "page.html").write_text("hello")
    shutil.copyfile(FIXTURES / "inference.rs", app / "src/lib.rs")
    shutil.copyfile(FIXTURES / "entry.rs", app / "src/main.rs")
    graph = json.loads(run("permissions", "--json"))
    bindings = {
        "HELP": {"type": "ai_search", "instance_name": "help-center"},
        "INFERENCE": {"type": "ai"}, "DOCS": {"type": "vectorize", "index_name": "support"}}
    assert graph["resources"]["Site"]["access"]["additional"] == {"resources": bindings}
    serve("models")
    run("build", "--stage", "prod", "--out", "models-release")
    site = verify_release(app, env, "models-release", "models.mjs")
    assert site["bindings"] == bindings and site["domain"] is None
    # An explicit fixture in the public directory must not become an asset,
    # even with a custom name. The provider should reject the entire build.
    exposed = public / "sample.json"
    fixture.rename(exposed)
    env["SPELTER_AI_FIXTURES"] = str(exposed)
    assert b"AI fixtures outside public assets" in run(
        "build", "--stage", "prod", "--out", "unsafe", expect_success=False)
    assert not (app / "unsafe").exists()
    assert b"AI fixtures outside public assets" in run("dev", "--prepare", expect_success=False)
    del env["SPELTER_AI_FIXTURES"]
    exposed.rename(fixture)
    # A missing or mismatched bindgen must preserve the same behavior on
    # worker-build's dev path, including bindings and the local fixture layer.
    if os.name == "posix":
        bindgen = base / "wasm-bindgen"
        bindgen.write_text("#!/bin/sh\necho wasm-bindgen 0.0.0\n")
        bindgen.chmod(0o755)
        env["PATH"] = str(base) + os.pathsep + env["PATH"]
        serve("models")
        assert (app / "target/spelter/dev-build/index_bg.wasm").is_file()
    print("Verified private AI permissions, local matching, missing fixtures, decisions, chat, streaming, gateway, catalog, search status, "
          "embeddings, AI Search, Vectorize search and mutations, binary replies and isolation of production modules.")


if __name__ == "__main__":
    handle_cancellation()
    if len(sys.argv) > 1:
        probe(sys.argv[1])
    else:
        with tempfile.TemporaryDirectory(prefix="spelter-ai-") as directory:
            check(Path(directory))
