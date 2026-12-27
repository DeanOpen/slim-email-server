// Stands in for the Worker, its Durable Object and the bucket. The rules are
// those of src/ledger.ts and src/gateway.ts.
import { createServer } from "node:http";

export class Worker {
  objects = new Map();
  sends = [];
  head = null;
  clean = false;
  lease = 0;
  problems = [];
  /** Called when a container asks to send, before and after the answer. */
  beforeYes = () => {};
  afterYes = () => {};

  async listen(host) {
    this.server = createServer((request, response) => this.answer(request, response).catch((error) => {
        // A container that was killed on purpose hangs up in the middle.
        if (!["ECONNRESET", "ERR_STREAM_PREMATURE_CLOSE"].includes(error.code)) this.problems.push(`${error}`);
      }));
    await new Promise((resolve) => this.server.listen(0, host, resolve));
    this.port = this.server.address().port;
  }

  /** The path that a new container uses: it stands for the lease. */
  begin() {
    this.start = { head: this.head, clean: this.clean, hold: false };
    this.clean = false;
    return `lease-${++this.lease}`;
  }

  async answer(request, response) {
    const [, lease, ...rest] = request.url.split("/");
    const path = rest.join("/");
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    const body = Buffer.concat(chunks);
    const end = (status, content) => response.writeHead(status).end(content);
    const holds = lease === `lease-${this.lease}`;

    if (path.startsWith("objects/")) {
      const name = path.slice("objects/".length);
      if (request.method === "PUT") {
        this.objects.set(name, body);
        return end(204);
      }
      return this.objects.has(name) ? end(200, this.objects.get(name)) : end(404);
    }
    if (path === "problem") {
      this.problems.push(body.toString());
      return end(204);
    }
    if (!holds) return end(409);
    const value = JSON.parse(body.toString());
    if (path === "start") return end(200, JSON.stringify(this.start));
    if (path === "commit") {
      const again = this.head?.manifest === value.head.manifest;
      if (!again && value.head.generation !== (this.head?.generation ?? 0) + 1) return end(409);
      this.head = value.head;
      this.clean = value.clean;
      return end(204);
    }
    if (path === "holds") return end(204);
    if (path === "send") {
      if (this.head.generation < value.generation) return end(409);
      this.sends.push(value);
      if (this.beforeYes() === "no answer") return;
      end(204);
      return this.afterYes();
    }
    if (path === "delete") {
      for (const name of value) for (const key of this.objects.keys()) if (key === name || (name.endsWith("/") && key.startsWith(name))) this.objects.delete(key);
      return end(204);
    }
    end(404);
  }
}
