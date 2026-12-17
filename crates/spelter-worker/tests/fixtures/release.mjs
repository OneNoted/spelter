// The published entry and Wasm use workerd's AI binding. Only the service
// that would process the inference request is replaced.
import { WorkerEntrypoint } from "cloudflare:workers";
import Inbox from "./index.js";

let calls = 0;
export class Backend extends WorkerEntrypoint {
  async fetch(request) {
    calls++;
    const name = request.headers.get("cf-consn-model-id");
    const { inputs: { model, state, questions } } = await request.json();
    const { type, instructions, criteria } = questions.result;
    if (request.method !== "POST" || new URL(request.url).pathname !== "/run" ||
        name !== "@cf/cloudflare/clef-flash" || model !== "clef-flash" ||
        state !== "I think this product is great" || type !== "choice" ||
        instructions !== "Where should we send this support request?" ||
        Object.keys(criteria).sort().join() !== "billing,bug,question") {
      throw new Error("The generated program sent an unexpected model request");
    }
    return Response.json({
      model, answers: { result: {
        type, choice: "question", confidence: 0.8,
        probabilities: { billing: 0.1, bug: 0.1, question: 0.8 }
      } }
    });
  }
}

export default class extends Inbox {
  async test() {
    const run = text => this.fetch(new Request("https://test.invalid/", { method: "POST", body: text }));
    if ((await run("   ")).status !== 400 || calls) throw new Error("blank request reached AI");
    const result = await run("I think this product is great");
    if (result.status !== 200 || await result.text() !== "question" || calls !== 1)
      throw new Error("The release modules did not use the test binding");
    console.log("The production Wasm sent one model request and returned the answer.");
  }
}
