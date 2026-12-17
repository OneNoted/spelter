// Wrangler bundles the generated JavaScript and all its inline snippets.
import { WorkerEntrypoint } from "cloudflare:workers";
import * as bindings from "./bindings.js";
export * from "./bindings.js";

const state = bindings.__worker_init_state();
class Worker extends WorkerEntrypoint {}
for (const name of ["fetch", "queue", "scheduled", "email"]) {
  const handler = bindings[name];
  if (!handler) continue;
  Worker.prototype[name] = async function (event) {
    if (state.criticalError) {
      bindings.__wbg_reset_state();
      state.criticalError = false;
      state.instanceId++;
    }
    try {
      return await handler.call(this, event, this.env, this.ctx);
    } catch (error) {
      if (error instanceof WebAssembly.RuntimeError) state.criticalError = true;
      throw error;
    }
  };
}
export default Worker;
