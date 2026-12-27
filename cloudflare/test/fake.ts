/**
 * Stands in for the container and the program in it, as far as the Worker sees
 * them. It keeps to the same order as the real program: mark a message as on
 * its way, copy, ask, hand it to the mail server, note that it was accepted.
 */
export interface Message {
  id: number;
  due: number;
  phase: "waiting" | "dispatching" | "accepted" | "held";
}

interface Data {
  owner: boolean;
  messages: Message[];
}

/** The outside world. */
export const world = {
  delivered: [] as number[],
  opened: [] as { token: string; at: number }[],
  refuseOpens: false,
  starts: 0,
  seen: [] as { hold: boolean; clean: boolean; generation: number }[],
  /** Die at this point of the next send. */
  dieAt: null as null | "copied" | "asked" | "delivered",
  refuseStop: false,
  startError: null as string | null,
  socketStatus: 101,
};

export function resetWorld(): void {
  Object.assign(world, { delivered: [], opened: [], refuseOpens: false, starts: 0, seen: [], dieAt: null, refuseStop: false, startError: null, socketStatus: 101 });
}

export class Died extends Error {}

export class Program {
  data: Data = { owner: false, messages: [] };
  generation = 0;
  up = false;
  sockets: WebSocket[] = [];

  constructor(
    private gateway: Fetcher,
    readonly env: Record<string, string>,
    private die: () => void,
  ) {}

  private async post(path: string, body: unknown = null): Promise<Response> {
    return this.gateway.fetch(`http://gateway.internal/${path}`, { method: "POST", body: JSON.stringify(body) });
  }

  async boot(): Promise<void> {
    if (world.startError) {
      await this.gateway.fetch("http://gateway.internal/problem", { method: "POST", body: world.startError });
      return this.die();
    }
    const start = await (await this.post("start")).json<{ head: null | { generation: number; manifest: string }; hold: boolean; clean: boolean }>();
    world.seen.push({ hold: start.hold, clean: start.clean, generation: start.head?.generation ?? 0 });
    if (start.head) {
      this.generation = start.head.generation;
      const manifest = await this.gateway.fetch(`http://gateway.internal/objects/${start.head.manifest}`);
      this.data = await manifest.json();
      for (const message of this.data.messages) {
        if (message.phase === "dispatching" || (start.hold && message.phase === "waiting")) message.phase = "held";
      }
    }
    await this.copy();
    this.up = true;
  }

  async copy(clean = false): Promise<boolean> {
    const generation = this.generation + 1;
    const manifest = `manifests/${String(generation).padStart(12, "0")}-${crypto.randomUUID()}`;
    await this.gateway.fetch(`http://gateway.internal/objects/${manifest}`, { method: "PUT", body: JSON.stringify(this.data) });
    const answer = await this.post("commit", { head: { generation, manifest, keyring: "ring" }, clean });
    if (answer.status !== 204) {
      this.die();
      return false;
    }
    this.generation = generation;
    return true;
  }

  /** Send what is due. */
  async work(now = Date.now()): Promise<void> {
    for (const message of this.data.messages) {
      if (message.phase !== "waiting" || message.due > now) continue;
      message.phase = "dispatching";
      if (!(await this.copy())) return;
      this.dieHere("copied");
      if ((await this.post("send", { action: message.id, generation: this.generation })).status !== 204) {
        message.phase = "waiting";
        return;
      }
      this.dieHere("asked");
      world.delivered.push(message.id);
      this.dieHere("delivered");
      message.phase = "accepted";
    }
  }

  private dieHere(point: NonNullable<typeof world.dieAt>): void {
    if (world.dieAt !== point) return;
    world.dieAt = null;
    this.die();
    throw new Died();
  }

  report() {
    const waiting = this.data.messages.filter((message) => message.phase === "waiting").map((message) => message.due);
    return { owner: this.data.owner, nextDue: waiting.length ? Math.min(...waiting) : null };
  }

  async control(request: Request): Promise<Response> {
    if (!this.up) throw new Error("connection refused");
    switch (new URL(request.url).pathname) {
      case "/ready":
        return new Response();
      case "/report":
        return Response.json(this.report());
      case "/opens":
        if (world.refuseOpens) return new Response(null, { status: 500 });
        world.opened.push(...(await request.json<typeof world.opened>()));
        return Response.json(null);
      case "/check":
        await this.work();
        return Response.json(this.report());
      case "/link": {
        const link = `slimemail://${this.data.owner ? "pair" : "setup"}?server=${this.env.SLIM_EMAIL_PUBLIC_URL}&id=abc&code=xyz`;
        return Response.json({ link, owner: this.data.owner });
      }
      case "/stop": {
        if (world.refuseStop) return new Response(null, { status: 500 });
        await this.copy(true);
        const report = this.report();
        for (const socket of this.sockets) socket.close(1000);
        setTimeout(() => this.die(), 1);
        return Response.json(report);
      }
    }
    return new Response(null, { status: 404 });
  }

  async public(request: Request): Promise<Response> {
    if (request.headers.get("Upgrade") === "websocket") {
      if (world.socketStatus !== 101) return new Response(null, { status: world.socketStatus });
      const pair = new WebSocketPair();
      pair[1].accept();
      this.sockets.push(pair[1]);
      return new Response(null, { status: 101, webSocket: pair[0] });
    }
    return Response.json({
      url: request.url,
      ip: request.headers.get("X-Slim-Email-Client-Ip"),
      token: request.headers.get("Authorization"),
      body: await request.text(),
    });
  }
}

export class FakeContainer {
  running = false;
  images = { server: "image@1" };
  image = "";
  program: Program | null = null;
  options: Record<string, unknown> = {};
  private gateway: Fetcher | null = null;
  private ended: (() => void)[] = [];

  async interceptOutboundHttp(_name: string, gateway: Fetcher): Promise<void> {
    this.gateway = gateway;
  }

  start(options: { image: string; env: Record<string, string> }): void {
    if (this.running) throw new Error("running already");
    this.running = true;
    this.image = options.image;
    this.options = options;
    world.starts++;
    const program = new Program(this.gateway!, options.env, () => {
      if (this.program === program) this.kill();
    });
    this.program = program;
    program.boot().catch((error) => console.error(error));
  }

  /** As if the machine lost power. */
  kill(): void {
    this.running = false;
    this.program = null;
    for (const end of this.ended.splice(0)) end();
  }

  async inspect() {
    return this.running ? { image: this.image, labels: {} } : null;
  }

  async destroy(): Promise<void> {
    this.kill();
  }

  async setInactivityTimeout(): Promise<void> {}

  monitor(): Promise<void> {
    return new Promise((resolve) => this.ended.push(resolve));
  }

  getTcpPort(port: number) {
    return {
      fetch: async (input: string | Request, init?: RequestInit) => {
        const request = new Request(input, init as RequestInit<RequestInitCfProperties>);
        const { program } = this;
        if (!program) throw new Error("connection refused");
        return port === 8081 ? program.control(request) : program.public(request);
      },
    };
  }
}
