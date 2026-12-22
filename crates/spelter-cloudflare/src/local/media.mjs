
// Wrangler runs this binding only on Cloudflare, and starts no session without an account to do it with.
// https://developers.cloudflare.com/stream/transform-videos/bindings/
local[bindings.media] = {
  input() {
    throw new Error("local Wrangler cannot convert media, which only Cloudflare does; this works once deployed");
  },
};
