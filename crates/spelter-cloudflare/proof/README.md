# What a Worker update can change

A push to an application repository can ship code. Its release needs no
authority to create a Worker, move a domain or acquire a new binding.
[Worker.lean](Worker.lean) contains the decision procedure that
[the publisher](../src/bin/spelter-publish.rs) actually runs.

## Check a release locally

Use Lean 4.35.0, installed directly or through elan. Run these commands
from the Spelter checkout pinned by the deployment workflow. The input is
a format 2 directory from `cargo spelter build --stage prod --out DIR` in
the app. Rebuild any format 1 release with the matching SDK.

```sh
cargo build --locked -p spelter-cloudflare --bin spelter-publish
SPELTER_STACK=sharing-is-caring SPELTER_DOMAIN=sharing.sh \
  target/debug/spelter-publish --check /path/to/release > receipt.json
jq -c .input receipt.json | (cd crates/spelter-cloudflare/proof && lean --run Worker.lean release)
```

The first check reads the modules and assets, verifies the digests and
target, reads the Wasm contract and checks each value against its Rust
type. It sends Lean the handler identities, field names, kinds and the
names of the bindings. The receipt contains this input, the policy hash
and the artifact digests. The replay should print `verified`. Neither
command needs credentials. The receipt is unsigned and conveys no right
to deploy. Treat text, numeric and boolean values in the release as public.

## What Lean checks during publication

The publisher embeds this policy at compile time. It checks the release
before requesting a state session. Under the stage lock the engine
passes its plan to the [approver](../src/remote/website/proof.rs). The
approver sends a projection of that plan and the same release evidence
to Lean. Only an `update` decision creates a permit. Before opening an
asset session or uploading code the provider sends the same review back
to Lean, together with the proposed operation and live URL settings. Only
the exact `upload` response lets it proceed. A denial, malformed response
or missing checker stops the deployment. A plan amendment requires a new run.

| Theorem | Consequence |
| --- | --- |
| `exactBindings` | The handler identities agree. Each required name occurs once, with its declared public kind. No unrequested variables or resource bindings occur. |
| `confinedWrites` | An approved plan belongs to the expected production stack. It contains at most one resource write, an update of the specified Worker. |
| `unchangedDomain` | The approved plan has exactly one custom domain. Its hostname is the expected hostname and its action is a no-op. |
| `noSideEffects` | Every approved row, including a no-op, has no rename, conditional action, pending cleanup, removal, change to protection or retention, or grant change. |
| `updateAuthorized` | An update decision requires exactly one such write. Changes are confined to the bundle, assets, public variables, CPU or subrequest limits and compatibility date. |
| `unchangedIsReadOnly` | An unchanged decision requires an approved plan with zero resource writes. |
| `uploadMatchesPlan` | A permitted operation targets the one approved Worker, has the release digest and exactly the required public variables, and finds an active version with preview and workers.dev URLs disabled. |

The policy requires exactly the expected Worker and an unchanged custom
domain, in either order. The [provider](../src/remote/mod.rs) also checks
the actual destination and intended inputs against the permit before an
upload. It checks the live version and digest after applying. A logical
resource write can involve several API requests. Locking and persisting
deployment state remain separate operations.

Run `scripts/check proof` to compile the theorems, inspect their axiom
dependencies, run [concrete examples](Checks.lean) and exercise the real
approver and provider against a simulated API. The check rejects any
axiom dependencies beyond Lean’s `propext` and `Quot.sound`.

## Trust boundary

These are theorems about **all inputs accepted by the Lean functions**.
They depend on Rust to represent the release and the locked plan
faithfully. The workflow, toolchain, parser, value checks, digest
comparison, provider and Cloudflare's execution of requests remain
trusted. A custom Wasm section can describe arbitrary code. It gives no
guarantee about the code's behaviour, including what it does with data
it can access. The policy does not prove that native declaration is
pure, the whole engine is correct or a multi-request upload is atomic.

This check runs in the protected Worker publisher. Direct
`cargo spelter deploy`, lower-level resources and other providers have
their own approval paths. Use a separate reviewed deployment for initial
provisioning or access changes.
