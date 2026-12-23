#!/usr/bin/env python3
import importlib.machinery
import importlib.util
from pathlib import Path

loader = importlib.machinery.SourceFileLoader("check", str(Path(__file__).with_name("check")))
check = importlib.util.module_from_spec(importlib.util.spec_from_loader("check", loader))
loader.exec_module(check)

EVERY = ["core", "postgres", "aws", "edge", "proof", "kubernetes"]
for changed, suites in [
    ([], []),
    (["README.md"], ["docs"]),
    (["docs/kubernetes.md"], ["docs", "kubernetes"]),
    (["crates/spelter-cloudflare/src/kv.rs"], ["core", "edge", "proof"]),
    (["crates/spelter-cloudflare/src/kv.rs", "docs/cloudflare.md"], ["core", "edge", "proof"]),
    (["crates/spelter-aws/src/lib.rs"], ["core", "aws", "proof"]),
    (["crates/spelter-image/src/lib.rs"], ["core", "edge", "proof", "kubernetes"]),
    (["crates/spelter-kubernetes/fixture/src/lib.rs"], ["core", "proof", "kubernetes"]),
    (["crates/spelter-postgres/src/lib.rs"], ["core", "postgres", "proof"]),
    (["state-worker/index.js"], ["edge"]),
    (["state-worker/README.md"], ["docs"]),
    (["scripts/test_kubernetes.py"], ["kubernetes"]),
    (["crates/spelter-core/src/lib.rs"], EVERY),
    (["crates/spelter-engine/proof/Grants.lean"], EVERY),
    (["Cargo.lock"], EVERY),
    (["README.md", "a-file-nobody-listed"], EVERY),
]:
    found = check.needed(changed)
    assert found == suites, f"{changed} needs {suites}, not {found}"
