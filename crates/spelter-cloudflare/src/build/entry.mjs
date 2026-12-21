import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";
import * as bindings from "./bindings.js";
export * from "./bindings.js";

const state = bindings.__worker_init_state();
async function run(call) {
  if (state.criticalError) {
    bindings.__wbg_reset_state();
    state.criticalError = false;
    state.instanceId++;
  }
  try {
    return await call();
  } catch (error) {
    if (error instanceof WebAssembly.RuntimeError) state.criticalError = true;
    throw error;
  }
}

class Worker extends WorkerEntrypoint {}
for (const name of ["fetch", "queue", "scheduled", "email"]) {
  const handler = bindings[name];
  if (!handler) continue;
  Worker.prototype[name] = function (event) {
    return run(() => handler.call(this, event, this.env, this.ctx));
  };
}
export default Worker;

export function durable(name) {
  class Hosted extends DurableObject {
    constructor(ctx, env) {
      super(ctx, env);
      ctx.blockConcurrencyWhile(() => this.started());
    }
    async started() {
      if (this.object && this.instance === state.instanceId) return this.object;
      this.instance = state.instanceId;
      this.object = await run(() => bindings.spelter_durable_start(name, this.ctx, this.env));
      return this.object;
    }
  }
  for (const method of ["fetch", "alarm", "webSocketMessage", "webSocketClose", "webSocketError"]) {
    Hosted.prototype[method] = async function (...args) {
      const object = await this.started();
      return run(() => object[method](...args));
    };
  }
  return Hosted;
}
