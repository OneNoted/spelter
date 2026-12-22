import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";
import * as bindings from "./bindings.js";
export * from "./bindings.js";

const state = bindings.__worker_init_state();
// A panic sets criticalError, then traps inside a task no promise of ours awaits, so nothing settles.
// https://docs.rs/crate/worker/0.9.0/source/src/init.rs
const pending = new Set();
let critical = state.criticalError;
Object.defineProperty(state, "criticalError", {
  get: () => critical,
  set(value) {
    critical = value;
    if (value) for (const panicked of pending) panicked();
  },
});
function reset() {
  if (state.criticalError) {
    bindings.__wbg_reset_state();
    state.criticalError = false;
    state.instanceId++;
  }
  return state.instanceId;
}
async function run(call, what, then = "it starts again with its next event") {
  reset();
  let panicked;
  const aborted = new Promise((_, reject) => {
    panicked = () => reject(new Error(`${what} stopped because the Worker's code panicked; ${then}`));
  });
  pending.add(panicked);
  try {
    return await Promise.race([call(), aborted]);
  } catch (error) {
    if (error instanceof WebAssembly.RuntimeError) state.criticalError = true;
    throw error;
  } finally {
    pending.delete(panicked);
  }
}

class Worker extends WorkerEntrypoint {}
for (const name of ["fetch", "queue", "scheduled", "tail", "email"]) {
  const handler = bindings[name];
  if (!handler) continue;
  Worker.prototype[name] = function (event) {
    const what = `the ${name} handler of the Worker ${this.env.SPELTER_FUNCTION}`;
    return run(() => handler.call(this, event, this.env, this.ctx), what);
  };
}
export default Worker;

export function workflow(name, WorkflowEntrypoint, NonRetryableError) {
  return class extends WorkflowEntrypoint {
    run(event, step) {
      const what = `the run of the workflow ${name}`;
      const then = "the instance fails and is not tried again, and the Worker's code starts again with its next event";
      return run(() => bindings.spelter_workflow_run(name, this.env, event, step, NonRetryableError), what, then);
    }
  };
}

export function entrypoint(name) {
  return class extends WorkerEntrypoint {
    spelterCall(call, args, build) {
      const what = `the call ${call} of the Worker entrypoint ${name}`;
      return run(() => bindings.spelter_worker_call(name, this.env, call, args, build), what);
    }
  };
}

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
        const what = `the start of the Durable Object class ${name}`;
        this.#starting = run(() => bindings.spelter_durable_start(name, this.ctx, this.env), what);
        this.#starting.catch(() => {
          if (this.#instance === instance) this.#instance = undefined;
        });
      }
      return this.#starting;
    }

    async #run(method, args) {
      let object = await this.#started();
      while (this.#instance !== reset()) object = await this.#started();
      const what = method === "spelterCall" ? `the call ${args[0]}` : `the ${method}`;
      return run(() => object[method](...args), `${what} of the Durable Object class ${name}`);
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
