# Spelter compared with Alchemy for a Rust application

Use the application as the unit of comparison. Can a new engineer run
it, change one handler, review the impact, and recover an interrupted
deployment? Can automation tell which resources changed and which
permissions the application gained?

The comparison uses the [published Alchemy 2.0.0-beta.88 release][release].
The [lifecycle checklist](parity.md) also uses a later source snapshot
with the same package version. [Local measurements](benchmarks.md) cover
two comparable applications. The other rows compare the published
interfaces with Spelter's tests. They do not predict relative performance.
The [test harness][tests] and [terminal][terminal] links describe
Alchemy's public guides. The remaining source links use the published revision.

On the [local Worker benchmark](benchmarks.md), five new Rust projects
took 17.7–18.6 seconds to serve the first response with dependencies
cached. Once warm, the edit times overlapped with Alchemy on Bun. Files
showed a different trade-off. Spelter was quick to plan an unchanged
stack, but recompiling after an edit cost more than either Alchemy run.

## What works today

| Workflow | What to try in Spelter | Where the comparison stops |
| --- | --- | --- |
| Create a project and inspect its [entry point][cli] | [Create a Worker, Kubernetes service, or provider](../README.md#try-it). Run `doctor`, `--help` and `commands` before compiling. Use `check` to type-check and `providers` to see the project's extensions. | The host must compile for stack operations. The first Rust build is expensive. |
| Declare [resources][resource] and [bindings][binding] beside handlers | [Links](../examples/links/src/lib.rs) wires Rust services. [Triage](../examples/triage/src/lib.rs) declares an AI client in the handler type. | A saved plan requires closed values. Arbitrary Rust closures can still run during authoring. |
| Change and test a [local stack][dev] | Run `dev`, or `dev -- COMMAND`. Test [Kubernetes](../scripts/test_kubernetes.py), [Workers](../scripts/test_worker_reload.py), and [Lambda](../scripts/test_aws_reload.py) through their listeners. | Each session has one dev provider. Multiple Workers can run together. Switching the set of Workers restarts Wrangler. |
| Reuse [application tests][tests] | Use [`app.test()`](stacks.md#testing) for a shared stage, or `.run()` for an isolated copy. The [same Notes HTTP tests](../scripts/notes-check) run [locally](../scripts/aws-local) and in [live verification](../scripts/verify-aws). | Choose local providers explicitly. The harness attempts teardown after errors and panics. Killing the process can leave resources behind. The AI starter uses local responses only. |
| Review changes in the [terminal][terminal] | [Read the plan](../crates/spelter/src/cli.rs), confirm work, and follow progress by resource. Use `plan --check --json` for unattended comparisons. | Spelter uses line output and yes/no prompts. It lacks Alchemy's interactive state explorer and arrow-key review. |
| Connect [accounts][profiles] | Use `auth profiles` for AWS or Kubernetes, `auth login` for AWS SSO or Wrangler, and `auth status` for an identity check. | The native tools own sessions. Spelter has no shared multi-provider profile editor, credential migration, or refresh service. Cloudflare status checks an API token. |
| [Plan and deploy][deploy] just one feature | [Select resources](stacks.md#deploy-part-of-a-stack) by name, path, or glob. Review dependencies and effective access. Save a plan, then interrupt and [resume](../crates/spelter/tests/selection.rs) it. | A partial deployment cannot rename resources or replace dependencies of omitted consumers. Use a full deploy to refresh outputs. The glob languages differ. |
| [Inspect state][state] and migrate a stage | List stages and IDs. Inspect, archive, or move Spelter state. Check [PostgreSQL locking](../crates/spelter-postgres/tests/shared.rs) and [D1](../state-worker). | A Spelter archive does not import Alchemy state. The CLI has no equivalent of remote store logs or a general account-wide purge. |
| Detect [drift][drift], repair, and destroy | [Files](../examples/files/tests/cli.rs) exercises the exit codes. [Recovery tests](../crates/spelter-engine/tests/simulation.rs) interrupt state writes. Review `plan --destroy` before teardown. | Repair uses recorded inputs. Missing secret material and some computed inputs require a new deployment. Rolling back application code means deploying a reviewed previous revision. |
| Fetch [logs][logs] and diagnose a failure | [Read history or tail](stacks.md#read-application-logs) by logical ID. Use `explain` to follow dependencies, `graph --dot` for diagrams, and `--json` for diagnostics. | CloudWatch and Workers Logs use polling. Kubernetes follows the pods selected at startup. There is no distributed trace viewer. |
| Author [providers][provider] and test lifecycle behavior | Generate a [standalone provider](providers.md), implement typed operations, and run `test-provider`. The Kubernetes provider uses the same public SDK. | The provider is trusted native code. A passing fixture cannot establish all behavior of a remote API. |
| Use [Workers AI][ai], [AI Search][search] and [Vectorize][index] | [Run a real Wasm handler](workers-ai.md) with local responses. Review AI, instance and index access. Check the Worker upload against a simulated API. | Fixtures do not run a model. Provisioning gateways, search instances and indexes, and live inference checks remain open. |
| Work with [secrets][secrets] and release a preview | Use named secret routes, encrypted generated attributes, a [saved approval](approvals.md), optional Lean checks, and [opt-in Worker stage URLs](cloudflare.md#website-sites-deployed-before). | Public previews require an explicit account subdomain and a cleanup step. Spelter has no hosted preview scheduler. Native application and provider code remain trusted. |

## Porting a deployment script

* **Stage and scope.** Pass `--stage` explicitly or replace `ALCHEMY_STAGE`
  with `SPELTER_STAGE`. Both tools use `dev_$USER` for local development
  and `live_$USER` for deployment by default. Alchemy's [dev command][dev]
  accepts selectors. Spelter's `dev NAME` picks a listener in the local
  stack. Use `--include` or `--exclude` with `plan` and `deploy`. Both
  tools require the [whole stage for teardown][flags].
* **Preflight.** Alchemy's [`provider check-env`][provider-cli] checks
  declared alternatives for CI environment variables. Spelter's `doctor`
  checks local tools, `providers` lists environment names, and `auth status`
  contacts the selected service. There is no single CI environment check.
* **Automation.** Replace Alchemy's global [`--log-format json` and
  `--no-input`][cli] with the flags listed by `cargo spelter commands --json`
  for each command. Use `plan --check --json` to distinguish a change from
  a failure. `deploy --yes --json` authorizes the initial plan. Use
  [`apply --expect`](approvals.md) to require a specific reviewed plan.
* **Drift and state.** Run `drift --json` separately in place of
  [`deploy --detect-drift`][deploy-cli]. `drift --repair` changes live
  objects. Spelter's `state migrate` transfers a stage between configured
  stores. Alchemy's [store bootstrap, teardown, logs and migration
  rollback][state] have no direct cross-provider equivalents.
* **AI calls.** Alchemy's [`AIClient.run`][ai] uses the model name to
  infer input and output types. Spelter offers typed operations such as
  `choose`, `embed_many` and `chat`. With `model(name).run::<T>(input)`,
  the caller chooses `T` and the handler decodes the response at runtime.
  The [Rust bindings](workers-ai.md) cover one AI Search instance and
  basic Vectorize operations. Query filters and vector namespaces remain open.

## When to switch

Use a new stage first. Confirm the application passes the same behavioral
checks in development and on its target platform. Review every granted
binding. Change one handler, a dependency, and a secret separately.
Check the second plan, an interrupted retry, drift repair, and teardown.
Test rollback with a previous build and a compatible data schema.

For an existing deployment, also verify how each physical object keeps
its identity and data. A matching name alone cannot transfer ownership.
Keep the original deployment and state until that handoff is proven.
The [earlier live checks](testing.md) cover specific AWS and Cloudflare
deployments. They do not qualify every application or the new AI paths.

[release]: https://github.com/alchemy-run/alchemy/releases/tag/v2.0.0-beta.88
[tests]: https://alchemy.run/testing/test-harness/
[terminal]: https://alchemy.run/cli/
[cli]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/Cli/main.ts
[resource]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/Resource.ts
[binding]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/Binding.ts
[dev]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/Cli/commands/dev.ts
[flags]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/Cli/commands/flags.ts
[provider-cli]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/Cli/commands/provider.ts
[deploy-cli]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/Cli/commands/deploy.ts
[profiles]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/Cli/commands/profile/commands.ts
[deploy]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/ResourceSelection.ts
[state]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/Cli/commands/state.ts
[drift]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/Drift.ts
[logs]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/Cli/commands/logs.ts
[provider]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/Provider.ts
[ai]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/cloudflare/src/Workers/AI.ts
[search]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/cloudflare/src/AI/QuerySearch.ts
[index]: https://github.com/alchemy-run/alchemy/blob/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/cloudflare/src/Vectorize/SearchIndex.ts
[secrets]: https://github.com/alchemy-run/alchemy/tree/2de9f7785a9089e270d93730e3172e7e50094e6c/packages/alchemy/src/Secrets
