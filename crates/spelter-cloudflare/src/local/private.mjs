
// Wrangler reaches a tunnel only through Cloudflare, so in local development this machine sends the request itself.
// https://developers.cloudflare.com/workers-vpc/configuration/vpc-services/
for (const name of bindings.private) {
  local[name] = {
    async fetch(request) {
      try {
        return await fetch(request);
      } catch (error) {
        const { origin } = new URL(request.url);
        throw new Error(`in local development this machine asks for ${origin} itself, without the tunnel, and got no answer: ${error.message}. Join that network, or declare another host for the local stage`);
      }
    },
  };
}
