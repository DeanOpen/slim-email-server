import { WorkerEntrypoint } from "cloudflare:workers";
import { type Env, NAME } from "./env";
import type { Head } from "./ledger";

const PIECE = /^(chunks|files|manifests)(\/[\w-]+)+$/;
const FOLDER = /^files(\/[\w-]+)+\/$/;

/**
 * All a container can reach of this Cloudflare account: its pieces in the
 * bucket, and the ledger. `lease` was given by the Durable Object that started
 * the container, so the container can't claim to be another.
 */
export class Gateway extends WorkerEntrypoint<Env, { lease: string }> {
  override async fetch(request: Request): Promise<Response> {
    const path = decodeURIComponent(new URL(request.url).pathname.slice(1));
    const { lease } = this.ctx.props;
    const server = this.env.SERVER.getByName(NAME);
    const answer = (yes: boolean) => new Response(null, { status: yes ? 204 : 409 });

    if (path.startsWith("objects/")) {
      const name = path.slice("objects/".length);
      if (!PIECE.test(name)) return new Response(null, { status: 400 });
      if (request.method === "GET") {
        const object = await this.env.BUCKET.get(name);
        return object ? new Response(object.body, { headers: { "Content-Length": `${object.size}` } }) : new Response(null, { status: 404 });
      }
      if (request.method === "PUT") {
        // A replaced container may still add pieces. No list names them.
        await this.env.BUCKET.put(name, request.body);
        return answer(true);
      }
      return new Response(null, { status: 405 });
    }

    if (request.method !== "POST") return new Response(null, { status: 405 });
    switch (path) {
      case "start": {
        const start = await server.startOf(lease);
        return start ? Response.json(start) : answer(false);
      }
      case "commit": {
        const { head, clean } = await request.json<{ head: Head; clean: boolean }>();
        return answer(await server.commit(lease, head, clean));
      }
      case "send": {
        const { action, generation } = await request.json<{ action: number; generation: number }>();
        return answer(await server.send(lease, action, generation));
      }
      case "holds":
        // Before a change at a calendar or meeting service.
        return answer(await server.holds(lease));
      case "delete": {
        const names = await request.json<string[]>();
        // What an old container takes for unused may be in use again.
        if (!(await server.holds(lease))) return answer(false);
        await this.delete(names.filter((name) => PIECE.test(name)));
        for (const folder of names.filter((name) => FOLDER.test(name))) {
          for (;;) {
            const { objects } = await this.env.BUCKET.list({ prefix: folder });
            if (!objects.length) break;
            await this.delete(objects.map((object) => object.key));
          }
        }
        return answer(true);
      }
      case "problem":
        await server.problem(lease, await request.text());
        return answer(true);
    }
    return new Response(null, { status: 404 });
  }

  private async delete(names: string[]): Promise<void> {
    for (let at = 0; at < names.length; at += 1000) await this.env.BUCKET.delete(names.slice(at, at + 1000));
  }
}
