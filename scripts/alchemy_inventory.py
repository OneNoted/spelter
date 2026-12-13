"""Index source declarations and test files in the pinned Alchemy checkout.

Run from the Spelter root with Python 3.11+. Without --json, print the package
table in docs/provider-inventory.md. --json emits every matched symbol and path.
"""
import argparse
import collections
import json
from pathlib import Path
import re
import subprocess
import tarfile

BASE = "7a86cceafbaecf9837326e7d4c06f10772e851fc"
DECL = re.compile(
    r"^export\s+const\s+(\w+)\s*=\s*(Resource|Action|Binding\.Service)"
    r"(?:<[^;()]{1,250}>)?\s*\(\s*(?:[\"']([^\"']+)[\"']|(\w+))?",
    re.MULTILINE,
)
TYPE_ID = re.compile(r'''(?:const|let)\s+(\w+)\s*=\s*["']([\w.-]+)["']''')
EXPORT = re.compile(r"^export\s+(?:async\s+)?(?:function|class|const)\s+(\w+)", re.MULTILINE)
KINDS = {"Resource": "resources", "Action": "actions", "Binding.Service": "bindings"}
CATEGORIES = ["resources", "bindings", "actions", "exports", "tests"]
TEST_PACKAGES = {"cluster": "effect-cluster", "auth": "better-auth", "website": "frontend-frameworks"}


def inventory(repo):
    packages = collections.defaultdict(lambda: {kind: [] for kind in CATEGORIES})
    integration = []
    # Archive the exact commit, independent of the current branch and untracked files.
    with subprocess.Popen(
        ["git", "-C", str(repo), "archive", BASE, "packages"], stdout=subprocess.PIPE
    ) as proc:
        with tarfile.open(fileobj=proc.stdout, mode="r|") as archive:
            for entry in archive:
                if not entry.isfile():
                    continue
                path = Path(entry.name)
                pkg = path.parts[1]
                if path.name == "package.json" and len(path.parts) == 3:
                    packages[pkg]
                if path.name.endswith((".test.ts", ".spec.ts", ".test.tsx")):
                    if pkg == "integration-tests" and len(path.parts) >= 5:
                        integration.append(path)
                    else:
                        packages[pkg]["tests"].append(entry.name)
                    continue
                if path.suffix not in (".ts", ".tsx") or path.parts[2] != "src":
                    continue
                source = archive.extractfile(entry).read().decode()
                ids = dict(TYPE_ID.findall(source))
                for match in DECL.finditer(source):
                    name, kind, literal, variable = match.groups()
                    packages[pkg][KINDS[kind]].append({
                        "name": name, "type": literal or ids.get(variable),
                        "path": entry.name, "line": source.count("\n", 0, match.start()) + 1,
                    })
                for name in EXPORT.findall(source):
                    packages[pkg]["exports"].append({"name": name, "path": entry.name})
        if proc.wait():
            raise SystemExit("git archive failed. The checkout needs the pinned commit.")
    for path in integration:
        prefix = path.parts[3].lower()
        package = TEST_PACKAGES.get(prefix, prefix)
        if package not in packages:
            package = "integration-tests"
        packages[package]["tests"].append(str(path))
    return dict(sorted(packages.items()))


def render(packages):
    print(f"""# Alchemy source inventory

The [pinned checkout](https://github.com/alchemy-run/alchemy/tree/{BASE}/packages)
contains {len(packages)} packages in this index. The columns count source declarations
and test files. They do not measure feature parity. One resource can expose
many separate operations, options, bindings and failure modes.

Run from the Spelter root to regenerate this table or inspect every symbol.
The argument is a local Alchemy clone containing the pinned commit.

```sh
python3 scripts/alchemy_inventory.py /path/to/alchemy > docs/provider-inventory.md
python3 scripts/alchemy_inventory.py /path/to/alchemy --json > /tmp/alchemy-inventory.json
```

The index matches exported const declarations using `Resource`, `Binding.Service`
or `Action` directly. Exports include top-level functions, classes and constants
for locating operations and helpers. Factory-generated types, re-exports,
nested methods and indirect constructors need a manual check. Zero matches
can still mean a package has a large API. Integration tests are grouped by
their top-level directory when a matching package exists. Unassigned tests
remain under `integration-tests`. See [the scenario checklist](parity.md) for
what works in Spelter.

| Package | Resources | Bindings | Actions | Exports | Test files |
| --- | ---: | ---: | ---: | ---: | ---: |""")
    for package, kinds in packages.items():
        counts = " | ".join(str(len(kinds[key])) for key in CATEGORIES)
        print(f"| [{package}](https://github.com/alchemy-run/alchemy/tree/{BASE}/packages/{package}) | {counts} |")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repo", type=Path)
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    packages = inventory(args.repo)
    if args.json:
        print(json.dumps({"commit": BASE, "packages": packages}, indent=2))
    else:
        render(packages)
