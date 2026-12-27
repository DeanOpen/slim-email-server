import { type Env, NAME } from "./env";
import { image, imageName, isToken, nothing, opensAddress } from "./opens";
import { form, linked, missing } from "./page";

export { Gateway } from "./gateway";
export { MailServer } from "./server";

/** The server believes only this header, and only we can set it. */
const CLIENT_IP = "X-Slim-Email-Client-Ip";

export default {
  async fetch(request, env, ctx): Promise<Response> {
    const url = new URL(request.url);
    const server = env.SERVER.getByName(NAME);
    const from = request.headers.get("CF-Connecting-IP") ?? "unknown";

    if (url.pathname.startsWith("/o/")) {
      const name = url.origin === opensAddress(env) ? imageName(request, url) : null;
      if (name === null) return nothing();
      // After the answer, which therefore says nothing about the name.
      if (isToken(name)) ctx.waitUntil(server.noteOpen(name, from));
      return image();
    }

    if (url.pathname.startsWith("/v1/")) {
      const headers = new Headers(request.headers);
      headers.set(CLIENT_IP, from);
      return server.fetch(new Request(request, { headers }));
    }

    if (url.pathname !== "/" && url.pathname !== "/connect") return nothing();
    const state = await server.page(url.origin);
    if (state === "elsewhere") return nothing();
    if (url.pathname === "/" && request.method === "GET") {
      return state === "ok" ? form() : missing(state);
    }
    if (url.pathname === "/connect" && request.method === "POST") {
      // Another site's form can't guess the password, but could use up tries.
      if (request.headers.get("Origin") !== url.origin) return new Response(null, { status: 403 });
      const type = request.headers.get("Content-Type") ?? "";
      const length = Number(request.headers.get("Content-Length") ?? Infinity);
      if (!type.startsWith("application/x-www-form-urlencoded") || !(length <= 4096)) return new Response(null, { status: 400 });
      const data = await request.formData();
      const result = await server.link(String(data.get("password") ?? ""), url.origin, from, data.get("revoke") === "1");
      if ("link" in result) return linked(result.link, result.setUp);
      const wait = result.wait ? ` Wait ${Math.ceil(result.wait / 1000)} seconds.` : "";
      return form(result.error + wait, result.wait ? 429 : 403);
    }
    if (url.pathname === "/connect" && request.method === "GET") return Response.redirect(`${url.origin}/`, 303);
    return nothing();
  },
} satisfies ExportedHandler<Env>;
