import json
import os
import secrets
import shutil
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
NOTES = ROOT / "examples/notes"
EDGE = ROOT / "examples/edge"


def cli(project, *args, failure=False, env=None):
    result = subprocess.run(
        ["cargo", "run", "--quiet", "--locked", "--", *args, "--stage", "demo"],
        cwd=project, text=True, capture_output=True, env=env,
    )
    if bool(result.returncode) != failure:
        raise AssertionError(f"{project} {args}\n{result.stdout}{result.stderr}")
    if failure:
        return result.stdout + result.stderr
    return result.stdout


def restore(policy):
    def imports(routes):
        return [{"reference": json.loads(r["name"]), "pointer": r["pointer"]} for r in routes]

    report = {key: policy[key] for key in ("format", "stack", "stage", "resolved")}
    if policy["secretOutputs"]:
        report["secret_outputs"] = policy["secretOutputs"]
    if policy["importedOutputs"]:
        report["imported_outputs"] = imports(policy["importedOutputs"])
    report["resources"] = {}
    for entry in policy["resources"]:
        subject = entry["subject"]
        resource = {key: subject[key] for key in ("kind", "lookup", "version", "destination", "target")}
        if subject["localProvider"]:
            resource["local"] = True
        if subject["configuration"] is not None:
            resource["provider"] = subject["configuration"]
        if entry["imports"]:
            resource["imports"] = imports(entry["imports"])
        access = {"bindings": {b["field"]: json.loads(b["statement"]) for b in entry["bindings"]},
                  "additional": json.loads(subject["additional"] or "null")}
        if entry["secrets"]:
            access["secrets"] = entry["secrets"]
        resource["access"] = access
        report["resources"][subject["id"]] = resource
    return report


def round_trip(project):
    raw = cli(project, "permissions", "--lean")
    read = raw + """
open Spelter
deriving instance Lean.ToJson for Route
deriving instance Lean.ToJson for Binding
deriving instance Lean.ToJson for Subject
deriving instance Lean.ToJson for Access
deriving instance Lean.ToJson for Policy
#eval IO.println (Lean.toJson stack.report).compress
"""
    result = subprocess.run(["lean", "--stdin"], input=read, text=True, capture_output=True)
    assert result.returncode == 0, result.stdout + result.stderr
    assert restore(json.loads(result.stdout)) == json.loads(cli(project, "permissions", "--json"))


def refused(project, name, claim):
    with tempfile.TemporaryDirectory() as directory:
        policy = Path(directory) / "false.lean"
        policy.write_text(f"import Spelter\nopen Spelter\n\ntheorem {name} : {claim} := by decide\n")
        output = cli(project, "prove", str(policy), failure=True)
        print(output, end="")
        assert f"{name}: Tactic `decide` proved that the proposition" in output, output


UNKNOWN = """
struct Unknown;
impl Bindings<lambda::Function> for Unknown {
    type Wiring = String;
    fn grant(_: &Scope) -> Result<spelter::Grant<lambda::Function, String>> {
        Ok(spelter::Grant::new("Custom", "unused")
            .allow(spelter_aws::iam::Statement::allow(["s3:RestoreObject"], ["*","\\"\\n#check False\\n--"])))
    }
    async fn connect(_: String, _: &lambda::Env) -> Result<Self> { Ok(Self) }
}
"""


def mutations(root):
    shutil.copytree(NOTES / "src", root / "src")
    shutil.copyfile(NOTES / "spelter.lean", root / "spelter.lean")
    shutil.copyfile(ROOT / "Cargo.lock", root / "Cargo.lock")
    dependencies = "\n".join(f"{name} = {{ path = {json.dumps(str(ROOT / 'crates' / name))} }}"
                             for name in ("spelter", "spelter-aws"))
    (root / "Cargo.toml").write_text(f"""
[workspace]
[package]
name = "notes-policy"
version = "0.1.0"
edition = "2024"
[lib]
name = "notes"
[dependencies]
{dependencies}
[profile.dev.package."*"]
debug = 0
""")
    subprocess.run(["cargo", "tree", "--offline", "--depth", "0"], cwd=root, check=True)
    (root / "Spelter.olean").write_bytes(b"invalid")
    (root / "stage.lean").write_text("""
import Spelter
theorem right_stage : stack.report.stage = "demo" := by decide
#eval show IO Unit from do
  if (← IO.getEnv "UNRELATED_CREDENTIAL").isSome then
    throw (IO.userError "inherited a credential")
""")
    env = dict(os.environ, LEAN_PATH=str(root), ELAN_TOOLCHAIN="invalid", UNRELATED_CREDENTIAL="test")
    print(cli(root, "prove", "stage.lean", env=env), end="")
    source = root / "src/lib.rs"
    original = source.read_text()
    anchor = "let api = cx.add(Api);"
    assert anchor in original, f"the notes stack no longer adds {anchor}"
    for client, url, expected in [
        ("s3::DeleteObject<Notes>", "", ["nobody_deletes_notes"]),
        ("()", ".url(true)", ["only_the_api_is_public"]),
        ("SecretValue<WriteToken>", "", ["the_write_token_reaches_only_the_api"]),
        ("Unknown", "", ["nobody_deletes_notes", "nobody_reads_old_versions",
                         "may do anything", "s3:RestoreObject"]),
    ]:
        other = f'cx.add(lambda::Function::new("Other").handler(other){url});'
        handler = f"""
async fn other(_deps: &{client}, _: Request) -> Result<Response<Body>> {{
    respond(200, "ok")
}}
"""
        source.write_text(original.replace(anchor, other + "\n    " + anchor)
                          + handler + (UNKNOWN if client == "Unknown" else ""))
        output = cli(root, "prove", failure=True)
        print(output, end="")
        for message in expected:
            assert message in output, output


if __name__ == "__main__":
    os.environ.setdefault("STATE_PASSPHRASE", secrets.token_urlsafe(32))
    for app in [NOTES, ROOT / "examples/jobs", EDGE]:
        print(cli(app, "prove"), end="")
        round_trip(app)
    refused(EDGE, "nobody_calls_the_api", 'stack.binders (.service "Api") = []')
    os.environ.setdefault("CARGO_TARGET_DIR", str(ROOT / "target"))
    (ROOT / "target").mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=ROOT / "target") as directory:
        mutations(Path(directory))
