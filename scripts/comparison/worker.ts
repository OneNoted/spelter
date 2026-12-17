import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Alchemy from "alchemy";
import * as Effect from "effect/Effect";
import Site from "./site.ts";

export default Alchemy.Stack("web-loop", {
  providers: Cloudflare.providers(), state: Alchemy.localState(),
}, Effect.gen(function* () {
  const site = yield* Site;
  return { url: site.url.as<string>() };
}));
