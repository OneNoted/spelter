import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as HttpServerResponse from "effect/http/HttpServerResponse";

export default Cloudflare.Worker(
  "Site",
  { main: import.meta.url, compatibility: { date: "2026-10-01" }, dev: { host: "127.0.0.1", port: 8777 } },
  Effect.gen(function* () {
    return {
      fetch: Effect.gen(function* () {
        return HttpServerResponse.text("revision-000");
      }),
    };
  }),
);
