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
FIXTURES = ROOT / "crates/spelter-cloudflare/tests/fixtures"


def workerd_binding(name, binding):
    # Match Miniflare's AI and Vectorize clients with local fetchers. https://github.com/cloudflare/workers-sdk/blob/b1ced56e11378efe3742c6eb51f96e70d572f0a4/packages/miniflare/src/plugins/ai/index.ts#L17-L32
    # https://github.com/cloudflare/workers-sdk/blob/b1ced56e11378efe3742c6eb51f96e70d572f0a4/packages/miniflare/src/plugins/vectorize/index.ts#L18-L46 and https://github.com/cloudflare/workers-sdk/blob/b1ced56e11378efe3742c6eb51f96e70d572f0a4/packages/miniflare/src/plugins/ai-search/index.ts#L23-L32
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


def deployable_module(app, run):
    document = json.loads(run("document", "--closed", "--stage", "prod"))
    worker, = [r for r in document["resources"] if r["type"] == "Cloudflare.Worker"]
    declared = {r["id"]: r["props"] for r in document["resources"]}
    for grant in worker["given"].values():
        for allow in grant["allow"]:
            for key, value in allow.items():
                if isinstance(value, dict) and "$ref" in value:
                    source, field = value["$ref"]
                    allow[key] = declared[source][field]
    return worker, Path(worker["props"]["module"]["path"])


def verify_module(app, env, worker, module, harness):
    bindings = [f'(name = "SPELTER_FUNCTION", text = {json.dumps(worker["id"])})',
                '(name = "SPELTER_STAGE", text = "prod")']
    for grant in worker["given"].values():
        for allow in grant["allow"]:
            bindings.append(workerd_binding(allow["name"], allow))
    modules = [f'(name = "check.mjs", esModule = embed "check.mjs")']
    for path in sorted(module.rglob("*")):
        if not path.is_file():
            continue
        name = path.relative_to(module).as_posix()
        kind = "wasm" if name.endswith(".wasm") else "esModule"
        embedded = os.path.relpath(path, app)
        modules.append(f'(name = {json.dumps(name)}, {kind} = embed {json.dumps(embedded)})')
    shutil.copyfile(FIXTURES / harness, app / "check.mjs")
    (app / "config.capnp").write_text(f"""
using Workerd = import "/workerd/workerd.capnp";
const backend :Workerd.ServiceDesignator = (name = "roundtrip", entrypoint = "Backend");
const config :Workerd.Config = (
  services = [(name = "roundtrip", worker = (
    compatibilityDate = {json.dumps(worker["props"]["compatibility_date"])},
    globalOutbound = "closed",
    bindings = [{", ".join(bindings)}],
    modules = [{", ".join(modules)}],
  )), (name = "closed", network = (allow = []))],
);
""")
    subprocess.run(["workerd", "test", "config.capnp"], cwd=app, env=env, check=True, timeout=30)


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
    elif phase == "invoice":
        assert post("Send my invoice") == (200, b"billing")
        assert post("x" * 2001)[0] == 400
    elif phase == "invalid":
        assert post("I need a receipt")[0] >= 500, "an undeclared choice was accepted"
    elif phase == "empty":
        assert post("I need a receipt")[0] >= 500, "a missing fixture used a live binding"
    elif phase == "models":
        assert post("test") == (200, b"ok")
    else:
        raise ValueError(phase)


QUEUE = """
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Ticket {
    pub text: String,
}

spelter::declare! {
    pub Tickets: spelter_cloudflare::queues::Queue<Ticket> =
        spelter_cloudflare::queues::Queue::new("Tickets");
}

#[derive(Bindings)]
pub struct FilingDeps {
    pub tickets: spelter_cloudflare::queues::Send<Tickets>,
}

pub async fn file(
    deps: &FilingDeps,
    batch: spelter_cloudflare::queues::Batch<Tickets>,
) -> Result<()> {
    for message in batch.messages() {
        deps.tickets.send(&message?.body).await?;
    }
    Ok(())
}

#[cfg(test)]
mod queue {
    use super::*;

    #[tokio::test]
    async fn queue_consumer_runs_natively() {
        let deps = FilingDeps { tickets: spelter_cloudflare::queues::Send::memory() };
        let batch = spelter_cloudflare::queues::Batch::new([Ticket { text: "hi".into() }]);
        file(&deps, batch).await.unwrap();
        assert_eq!(deps.tickets.sent().len(), 1);
    }
}
"""


def check(base):
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("SPELTER_", "CLOUDFLARE_", "CF_", "CARGO_TARGET_", "CARGO_BUILD_BUILD_DIR"))}
    env.update(CARGO_NET_OFFLINE="true", CARGO_PROFILE_DEV_DEBUG="0")
    cli = (ROOT / os.environ.get("CARGO_TARGET_DIR", "target")).resolve() / "debug/cargo-spelter"
    app = base / "support-desk"
    subprocess.run([cli, "new", "worker", app.name, "--ai", "--sdk", "bundled"],
                   cwd=base, env=env, check=True)
    manifest = (app / "Cargo.toml").read_text()
    for ceremony in ("[package.metadata", "crate-type", "target.'cfg", "worker ="):
        assert ceremony not in manifest, ceremony
    assert "cfg(" not in (app / "src/lib.rs").read_text() + (app / "src/main.rs").read_text()

    def run(*args, expect_success=True):
        result = subprocess.run([cli, *args], env=env, cwd=app,
                                capture_output=True, timeout=600)
        if (result.returncode == 0) != expect_success:
            raise SystemExit(f"{args} returned {result.returncode} (expected success={expect_success})\n"
                             + result.stderr.decode(errors="replace")[-3500:])
        if args[0] == "dev":
            assert b"Unable to fetch the `Request.cf` object" not in result.stderr
        return result.stdout if expect_success else result.stderr

    def serve(phase):
        run("dev", "--", sys.executable, Path(__file__).resolve(), phase)

    subprocess.run(["cargo", "fmt", "--all", "--", "--check"], cwd=app, env=env, check=True)
    serve("sample")
    subprocess.run(["cargo", "test", "--quiet"], cwd=app, env=env, check=True, timeout=600)
    handler = app / "src/lib.rs"
    original = handler.read_text()
    handler.write_text(original + '\n#[cfg(target_arch="wasm32")] fn bad() -> u32 { "source-marker" }\n')
    failure = run("check", "--json", expect_success=False)
    assert b"source-marker" not in failure
    diagnostics = [json.loads(line).get("compiler", {}) for line in failure.splitlines()]
    assert any(d.get("code") == "E0308" and d["target"] == "wasm32-unknown-unknown"
               and d["positions"][0]["file"] == "src/lib.rs" for d in diagnostics)
    handler.write_text(original + QUEUE)
    assert json.loads(run("check", "--json"))["checked"] == ["host", "wasm32-unknown-unknown"]
    subprocess.run(["cargo", "test", "--quiet", "--", "queue"], cwd=app, env=env, check=True, timeout=600)
    handler.write_text(original)
    assert json.loads(run("check", "--json"))["checked"] == ["host", "wasm32-unknown-unknown"]
    graph = json.loads(run("permissions", "--stage", "prod", "--json"))
    assert list(graph["resources"]) == ["Inbox"]
    assert graph["resources"]["Inbox"]["access"]["bindings"] == {"ai": [{"name": "AI", "type": "ai"}]}
    assert graph["stack"] == app.name
    config = Path(json.loads(run("dev", "--prepare"))[0])
    assert not list(config.parent.rglob("cf.json")), "Wrangler fetched Request.cf"
    generated = json.loads(config.read_text())
    assert "ai" not in generated and "AI" not in generated["vars"]
    fixture = app / "ai.fixtures.json"
    wrong = json.loads(fixture.read_text())
    first = wrong["calls"][0]
    wrong["calls"].append(dict(first, input=dict(first["input"], state="Send my invoice")))
    fixture.write_text(json.dumps(wrong))
    serve("invoice")
    wrong["calls"][0]["output"]["answers"]["result"]["choice"] = "undeclared"
    fixture.write_text(json.dumps(wrong))
    serve("invalid")
    fixture.unlink()
    serve("empty")
    fixture.write_text("SPELTER_INVALID_LOCAL_FIXTURE_SENTINEL")
    run("dev", "--prepare", expect_success=False)
    worker, module = deployable_module(app, run)
    verify_module(app, env, worker, module, "release.mjs")
    for path in module.rglob("*"):
        if path.is_file():
            contents = path.read_bytes()
            for marker in (b"ai.fixtures.json", b"The app crashed", b"SPELTER_AI_FIXTURES",
                           b"SPELTER_INVALID_LOCAL_FIXTURE_SENTINEL", str(app).encode()):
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
    (app / "tests/route.rs").unlink()
    shutil.copyfile(FIXTURES / "inference.rs", app / "src/lib.rs")
    graph = json.loads(run("permissions", "--json"))
    bindings = graph["resources"]["Inbox"]["access"]["bindings"]
    assert bindings == {
        "ai": [{"name": "AI", "type": "ai"}],
        "docs": [{"name": "DOCS", "type": "vectorize", "index_name": {"$ref": ["Docs", "name"]}}],
        **{field: [{"name": "HELP", "type": "ai_search", "instance_name": {"$ref": ["Help", "name"]}}]
           for field in ("help", "files")},
    }, bindings
    assert graph["resources"]["Help"]["lookup"] is True
    serve("models")
    worker, module = deployable_module(app, run)
    verify_module(app, env, worker, module, "models.mjs")
    print("Verified a scaffold without ceremony, a native handler test, private AI permissions, local matching, "
          "missing fixtures, decisions, chat, streaming, gateway, catalog, search status, embeddings, "
          "AI Search, Vectorize search and mutations, binary replies, and modules free of fixtures.")


if __name__ == "__main__":
    handle_cancellation()
    if len(sys.argv) > 1:
        probe(sys.argv[1])
    else:
        scratch = ROOT / "target" / "spelter-tests"
        scratch.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="spelter-ai-", dir=scratch) as directory:
            check(Path(directory))
