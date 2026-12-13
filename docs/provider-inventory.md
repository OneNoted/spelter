# Alchemy source inventory

The [pinned checkout](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages)
contains 48 packages in this index. The columns count source declarations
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
| --- | ---: | ---: | ---: | ---: | ---: |
| [1password](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/1password) | 0 | 0 | 0 | 15 | 1 |
| [acme](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/acme) | 2 | 1 | 0 | 60 | 7 |
| [ai](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/ai) | 0 | 0 | 0 | 108 | 16 |
| [alchemy](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/alchemy) | 6 | 0 | 0 | 1417 | 134 |
| [alchemy-test](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/alchemy-test) | 0 | 0 | 0 | 97 | 11 |
| [archil](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/archil) | 8 | 11 | 0 | 147 | 14 |
| [aws](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/aws) | 720 | 2904 | 0 | 9657 | 1170 |
| [axiom](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/axiom) | 8 | 0 | 0 | 28 | 10 |
| [azure](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/azure) | 83 | 1361 | 0 | 7201 | 1388 |
| [better-auth](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/better-auth) | 0 | 0 | 0 | 29 | 13 |
| [boat](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/boat) | 4 | 2 | 0 | 73 | 11 |
| [cloudflare](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/cloudflare) | 249 | 55 | 0 | 1649 | 607 |
| [cloudflare-runtime](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/cloudflare-runtime) | 0 | 0 | 0 | 791 | 118 |
| [cloudflare-test-tools](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/cloudflare-test-tools) | 0 | 0 | 0 | 25 | 0 |
| [convex](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/convex) | 13 | 8 | 0 | 176 | 32 |
| [daytona](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/daytona) | 6 | 9 | 0 | 143 | 21 |
| [digitalocean](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/digitalocean) | 69 | 35 | 0 | 396 | 64 |
| [docker](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/docker) | 7 | 0 | 0 | 112 | 21 |
| [domain](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/domain) | 1 | 0 | 0 | 790 | 99 |
| [doppler](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/doppler) | 0 | 0 | 0 | 11 | 0 |
| [drizzle](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/drizzle) | 1 | 0 | 0 | 9 | 1 |
| [e2b](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/e2b) | 4 | 13 | 0 | 103 | 15 |
| [effect-cluster](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/effect-cluster) | 2 | 0 | 0 | 159 | 15 |
| [fly](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/fly) | 8 | 20 | 0 | 368 | 54 |
| [frontend-frameworks](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/frontend-frameworks) | 0 | 0 | 0 | 570 | 91 |
| [gcp](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/gcp) | 894 | 200 | 0 | 7785 | 1117 |
| [git](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/git) | 0 | 0 | 0 | 415 | 29 |
| [github](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/github) | 29 | 16 | 0 | 181 | 31 |
| [hetzner](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/hetzner) | 16 | 5 | 0 | 172 | 53 |
| [infisical](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/infisical) | 2 | 0 | 0 | 22 | 2 |
| [integration-tests](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/integration-tests) | 0 | 0 | 0 | 0 | 35 |
| [kubernetes](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/kubernetes) | 3 | 0 | 0 | 81 | 9 |
| [modal](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/modal) | 0 | 26 | 0 | 267 | 24 |
| [neon](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/neon) | 17 | 12 | 0 | 204 | 62 |
| [node-utils](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/node-utils) | 0 | 0 | 0 | 30 | 7 |
| [opencode](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/opencode) | 0 | 0 | 0 | 32 | 1 |
| [pi](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/pi) | 0 | 0 | 0 | 54 | 9 |
| [pkg](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/pkg) | 0 | 0 | 0 | 97 | 2 |
| [planetscale](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/planetscale) | 9 | 0 | 0 | 52 | 14 |
| [polar](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/polar) | 9 | 99 | 0 | 252 | 10 |
| [prisma](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/prisma) | 14 | 4 | 0 | 373 | 49 |
| [railway](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/railway) | 7 | 13 | 0 | 393 | 69 |
| [redis](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/redis) | 0 | 0 | 0 | 33 | 2 |
| [rivet](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/rivet) | 4 | 0 | 0 | 254 | 20 |
| [sql](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/sql) | 0 | 0 | 0 | 93 | 15 |
| [stripe](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/stripe) | 40 | 54 | 0 | 273 | 45 |
| [turso](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/turso) | 8 | 2 | 0 | 41 | 9 |
| [workerd](https://github.com/alchemy-run/alchemy/tree/7a86cceafbaecf9837326e7d4c06f10772e851fc/packages/workerd) | 7 | 9 | 0 | 143 | 14 |
