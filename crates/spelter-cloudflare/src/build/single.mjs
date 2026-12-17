// The wasm-bindgen glue is above, in this same file.
import { WorkerEntrypoint } from "cloudflare:workers";

const spelterHandlers = { fetch, queue, scheduled };
const spelterState = __worker_init_state();
class SpelterWorker extends WorkerEntrypoint {}
for (const [name, handler] of Object.entries(spelterHandlers)) {
  SpelterWorker.prototype[name] = async function (event) {
    if (spelterState.criticalError) {
      __wbg_reset_state();
      spelterState.criticalError = false;
      spelterState.instanceId++;
    }
    try {
      return await handler.call(this, event, this.env, this.ctx);
    } catch (error) {
      if (error instanceof WebAssembly.RuntimeError) spelterState.criticalError = true;
      throw error;
    }
  };
}
export default SpelterWorker;
