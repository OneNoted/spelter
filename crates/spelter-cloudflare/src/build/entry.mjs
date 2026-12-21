import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";
import * as bindings from "./bindings.js";
export * from "./bindings.js";

const state = bindings.__worker_init_state();
function reset() {
  if (state.criticalError) {
    bindings.__wbg_reset_state();
    state.criticalError = false;
    state.instanceId++;
  }
  return state.instanceId;
}
async function run(call) {
  reset();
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
  return class extends DurableObject {
    #instance;
    #starting;

    constructor(ctx, env) {
      super(ctx, env);
      ctx.blockConcurrencyWhile(() => this.#started());
    }

    #started() {
      const instance = reset();
      if (this.#instance !== instance) {
        this.#instance = instance;
        this.#starting = run(() => bindings.spelter_durable_start(name, this.ctx, this.env));
        this.#starting.catch(() => {
          if (this.#instance === instance) this.#instance = undefined;
        });
      }
      return this.#starting;
    }

    async #run(method, args) {
      let object = await this.#started();
      while (this.#instance !== reset()) object = await this.#started();
      return run(() => object[method](...args));
    }

    fetch(...args) {
      return this.#run("fetch", args);
    }

    alarm(...args) {
      return this.#run("alarm", args);
    }

    webSocketMessage(...args) {
      return this.#run("webSocketMessage", args);
    }

    webSocketClose(...args) {
      return this.#run("webSocketClose", args);
    }

    webSocketError(...args) {
      return this.#run("webSocketError", args);
    }

    spelterCall(...args) {
      return this.#run("spelterCall", args);
    }
  };
}
