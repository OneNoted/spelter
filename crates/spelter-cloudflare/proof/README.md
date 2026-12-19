# What a Worker update can change

A push to an application repository can ship code. Its release needs no
authority to create a Worker, move a domain or acquire a new binding.
[Worker.lean](Worker.lean) contains the decision procedure that
[the publisher](../src/bin/spelter-publish.rs) actually runs.

## Check a release locally

Use Lean 4.35.0, installed directly or through elan. Run these commands
from the Spelter checkout pinned by the deployment workflow. The input is
a format 3 directory from `cargo spelter build --stage prod --out DIR` in
the app. Rebuild older releases with the matching SDK.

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

## Permit scope

The publisher checks the release before requesting state. Under lock,
[Lean](Worker.lean) permits only an unchanged production site or one
Worker update with an unchanged custom domain. Only the bundle, assets,
public variables, CPU or subrequest limits and compatibility date can change.
No grant, cleanup, rename, protection or retention changes are allowed.
An unchanged decision permits no writes. Before an asset session or upload,
the provider rechecks the exact operation, target, digest, typed bindings
and active version with preview and workers.dev URLs disabled. A denial,
missing checker or malformed reply stops publication. Rerun after any
amendment. The provider checks the live version and digest afterwards.
State writes are separate.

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
