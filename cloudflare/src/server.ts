import { DurableObject } from "cloudflare:workers";
import type { Env } from "./env";
import { type Head, Ledger, type Start } from "./ledger";
import { nothing, Opens, opensAddress } from "./opens";
import { interval, type Plan, retryAt, stayUntil, wakeAt } from "./schedule";
import { goodPassword, same, serverKey } from "./secrets";

/** Devices' requests, and what only this object may ask of the container. */
const PUBLIC_PORT = 8080;
const CONTROL_PORT = 8081;
/** Where the container reaches `Gateway`. No such name exists outside. */
export const GATEWAY = "gateway.internal";

const SECOND = 1000;
const START_PATIENCE = 10 * 60 * SECOND;
/** A device waits this long for a container that starts, then asks again. */
const ANSWER_PATIENCE = 25 * SECOND;
const MINUTE_PATIENCE = 60 * SECOND;
const CHECK_PATIENCE = 3 * 60 * SECOND;
const STOP_PATIENCE = 60 * SECOND;
const HOUR = 60 * 60 * SECOND;
/** If this object is gone for good, its container ends by itself. */
const ORPHAN_LIFE = 15 * 60 * SECOND;

/** What the container says about itself. */
export interface Report {
  owner: boolean;
  /** When something has to happen next (ms since 1970). */
  nextDue: number | null;
}

export type Connect = { link: string; setUp: boolean } | { error: string; wait?: number };

interface Socket {
  url: string;
  headers: [string, string][];
}

export class MailServer extends DurableObject<Env> {
  ledger: Ledger;
  opens: Opens;
  private booting: Promise<void> | null = null;
  private stopping: Promise<void> | null = null;
  private watched = false;
  private used = 0;
  private planned: number | null = null;
  private upstream = new Map<WebSocket, WebSocket>();

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    this.ledger = new Ledger(ctx.storage);
    this.opens = new Opens(ctx.storage.sql);
    // Not known after this object was away: assume that a device just asked.
    if (this.container.running) this.used = Date.now();
  }

  protected get container(): Container {
    if (!this.ctx.container) throw new Error("this Worker was deployed without its container");
    return this.ctx.container;
  }

  private get plan(): Plan {
    return {
      instant: this.env.MODE === "instant",
      interval: interval(this.env.CHECK_MINUTES),
      due: this.ledger.get<Report>("report")?.nextDue ?? null,
      used: this.used,
    };
  }

  // Starting and stopping

  /** Resolves when the server in the container answers. */
  private async ready(): Promise<void> {
    while (this.stopping) await this.stopping;
    if (this.container.running && this.booting) return this.booting;
    this.booting = this.boot().catch(async (error) => {
      this.booting = null;
      this.failed(error);
      throw error;
    });
    // Not every caller waits to the end.
    this.booting.catch(() => {});
    return this.booting;
  }

  private async boot(): Promise<void> {
    if (!this.container.running) await this.start();
    this.watch();
    await this.container.setInactivityTimeout(this.plan.instant ? 6 * HOUR : ORPHAN_LIFE);
    const until = Date.now() + START_PATIENCE;
    while (!(await this.answers())) {
      if (!this.container.running) throw new Error(this.ledger.get<string>("problem") ?? "the container stopped while starting");
      if (Date.now() > until) {
        await this.container.destroy();
        throw new Error("the container took too long to start");
      }
      await scheduler.wait(200);
    }
    this.ledger.set("problem", null);
    this.ledger.set("failures", null);
    for (const socket of this.ctx.getWebSockets()) this.ctx.waitUntil(this.attach(socket));
  }

  private async start(): Promise<void> {
    const key = await serverKey(this.env.SLIM_EMAIL_KEY);
    if (!key) throw new Error("SLIM_EMAIL_KEY is missing or too simple");
    const lease = crypto.randomUUID();
    const found = this.ledger.get<Head>("head") ? null : await this.findCopy();
    this.ledger.set("start", this.ledger.begin(lease, found));
    this.ledger.set("problem", null);
    // The lease goes with the container: it can't show another one's.
    const gateway = (this.ctx as unknown as { exports: { Gateway(options: { props: { lease: string } }): Fetcher } }).exports.Gateway({
      props: { lease },
    });
    await this.container.interceptOutboundHttp(GATEWAY, gateway);
    this.container.start({
      image: this.container.images.server!,
      instance: "lite",
      // Mail servers are reached directly.
      enableInternet: true,
      env: { SLIM_EMAIL_KEY: key, ...this.settings() },
    });
    this.ledger.set("settings", this.settings());
  }

  /** What the container is told, but for the key. */
  private settings(): Record<string, string> {
    const opens = opensAddress(this.env);
    return {
      SLIM_EMAIL_PUBLIC_URL: this.ledger.get<string>("origin") ?? "https://unknown.invalid",
      // Port 0: the images are served here.
      ...(opens && { SLIM_EMAIL_OPENS_URL: opens, SLIM_EMAIL_OPENS_PORT: "0" }),
    };
  }

  /** A copy left in the bucket by a server whose Durable Object is gone. */
  private async findCopy(): Promise<Head | null> {
    const keyring = await this.env.BUCKET.get("keyring.json");
    if (!keyring) return null;
    let last: string | undefined;
    let cursor: string | undefined;
    do {
      const page = await this.env.BUCKET.list({ prefix: "manifests/", cursor });
      last = page.objects.at(-1)?.key ?? last;
      cursor = page.truncated ? page.cursor : undefined;
    } while (cursor);
    const generation = Number(last?.match(/^manifests\/(\d+)-/)?.[1]);
    if (!last || !generation) return null;
    return { generation, manifest: last, keyring: await keyring.text() };
  }

  private watch(): void {
    if (this.watched) return;
    this.watched = true;
    const ended = () => {
      this.watched = false;
      this.booting = null;
    };
    this.ctx.waitUntil(this.container.monitor().then(ended, ended));
  }

  private async answers(): Promise<boolean> {
    try {
      return (await this.control("ready", 2 * SECOND)).ok;
    } catch {
      return false;
    }
  }

  private control(path: string, patience: number, body?: unknown): Promise<Response> {
    return this.container.getTcpPort(CONTROL_PORT).fetch(`http://container/${path}`, {
      method: "POST",
      body: JSON.stringify(body ?? {}),
      signal: AbortSignal.timeout(patience),
    });
  }

  private async ask<T>(path: string, patience: number, body?: unknown): Promise<T> {
    const response = await this.control(path, patience, body);
    if (!response.ok) throw new Error(`the server couldn't ${path}`);
    return response.json();
  }

  /** End the container after a last copy. */
  private stop(): Promise<void> {
    this.stopping ??= (async () => {
      const container = this.container;
      try {
        this.ledger.set("report", await this.ask<Report>("stop", STOP_PATIENCE));
        for (let tries = 0; container.running && tries < 50; tries++) await scheduler.wait(100);
      } catch (error) {
        this.failed(error);
      }
      // Without a last copy the next start knows that this end wasn't clean.
      if (container.running) await container.destroy();
      this.booting = null;
      this.upstream.clear();
    })().finally(() => {
      this.stopping = null;
    });
    return this.stopping;
  }

  private failed(error: unknown): void {
    // The container's own words, if it had any, say more.
    const problem = this.ledger.get<string>("problem") ?? (error instanceof Error ? error.message : "unknown problem");
    this.ledger.set("problem", problem);
    console.error(problem);
  }

  // Time

  private async wake(at: number): Promise<void> {
    this.planned = at;
    await this.ctx.storage.setAlarm(at);
  }

  override async alarm(): Promise<void> {
    this.planned = null;
    let next: number | null = null;
    try {
      next = await this.act();
    } catch (error) {
      this.failed(error);
      const failures = (this.ledger.get<number>("failures") ?? 0) + 1;
      this.ledger.set("failures", failures);
      next = retryAt(failures, Date.now());
    }
    // Always: an alarm that isn't set again would be the last one.
    if (next !== null) await this.wake(next);
  }

  private async act(): Promise<number | null> {
    const asleep = !this.container.running;
    if (asleep || !this.booting) await this.ready();
    if (await this.outdated()) {
      await this.stop();
      await this.ready();
    }
    await this.handOver();
    let now = Date.now();
    const checked = this.ledger.get<number>("checked") ?? 0;
    let report: Report;
    if (this.plan.instant) {
      report = await this.ask<Report>("report", 30 * SECOND);
    } else if (asleep || now - checked >= this.plan.interval || (this.plan.due ?? Infinity) <= now) {
      report = await this.ask<Report>("check", CHECK_PATIENCE);
      this.ledger.set("checked", Date.now());
    } else {
      report = await this.ask<Report>("report", 30 * SECOND);
    }
    this.ledger.set("report", report);
    now = Date.now();
    const stay = stayUntil(this.plan, now);
    if (stay !== null) return stay;
    await this.stop();
    const last = this.ledger.get<Report>("report");
    // Before somebody sets it up there is nothing to wake for.
    return last?.owner === false ? null : wakeAt(this.plan, Date.now());
  }

  /** Tell the server which messages were opened. Mail doesn't wait for this. */
  private async handOver(): Promise<void> {
    if (!opensAddress(this.env)) return this.opens.clear();
    try {
      for (let opens = this.opens.waiting(); opens.length; opens = this.opens.waiting()) {
        await this.ask("opens", MINUTE_PATIENCE, opens);
        this.opens.handedOver(opens);
      }
    } catch {
      console.error("opens couldn't be handed over; they wait");
    }
  }

  /** A new version or new settings were deployed while the container ran. */
  private async outdated(): Promise<boolean> {
    if (JSON.stringify(this.ledger.get("settings")) !== JSON.stringify(this.settings())) return true;
    const info = await this.container.inspect();
    return !!info?.image && info.image !== this.container.images.server;
  }

  private async noteUse(): Promise<void> {
    this.used = Date.now();
    const look = stayUntil(this.plan, this.used)!;
    this.planned ??= await this.ctx.storage.getAlarm();
    if (this.planned === null || this.planned > look) await this.wake(look);
  }

  // Devices

  /**
   * An address only for images answers nothing else. When it is the server's
   * own address too, everything is answered.
   */
  private elsewhere(origin: string): boolean {
    const known = this.ledger.get<string>("origin");
    return origin === opensAddress(this.env) && known !== null && known !== origin;
  }

  noteOpen(token: string, from: string): void {
    this.opens.note(token, from, Date.now());
  }

  override async fetch(request: Request): Promise<Response> {
    if (this.elsewhere(new URL(request.url).origin)) return nothing();
    if (!this.ledger.get("origin")) this.ledger.set("origin", new URL(request.url).origin);
    await this.noteUse();
    const started = await Promise.race([
      this.ready().then(
        () => "yes",
        () => "failed",
      ),
      scheduler.wait(ANSWER_PATIENCE).then(() => "later"),
    ]);
    if (started !== "yes") {
      const body = { code: "busy", message: "The server is starting. Try again soon.", retryAfterMs: 5000 };
      return Response.json(body, { status: 503, headers: { "Retry-After": "5" } });
    }
    if (request.headers.get("Upgrade") === "websocket") return this.openSocket(request);
    const port = this.container.getTcpPort(PUBLIC_PORT);
    // Its address would be a public one, and http.
    return port.fetch(new Request(request.url.replace(/^https:/, "http:"), request));
  }

  // A device's event connection lives here, so it can stay open at no cost
  // while the container sleeps.

  private async openSocket(request: Request): Promise<Response> {
    const details: Socket = { url: request.url.replace(/^https:/, "http:"), headers: [...request.headers] };
    const upstream = await this.dial(details);
    if (!upstream.webSocket) return upstream;
    const pair = new WebSocketPair();
    this.ctx.acceptWebSocket(pair[1]);
    pair[1].serializeAttachment(details);
    this.join(pair[1], upstream.webSocket);
    return new Response(null, { status: 101, webSocket: pair[0] });
  }

  private dial(details: Socket): Promise<Response> {
    return this.container.getTcpPort(PUBLIC_PORT).fetch(details.url, { headers: details.headers });
  }

  private join(device: WebSocket, upstream: WebSocket): void {
    upstream.accept();
    this.upstream.set(device, upstream);
    upstream.addEventListener("message", (event) => {
      try {
        device.send(event.data);
      } catch {
        upstream.close();
      }
    });
    const ended = () => {
      if (this.upstream.get(device) !== upstream) return;
      this.upstream.delete(device);
      if (this.stopping || !this.container.running) return;
      // The server closed it, perhaps because the device was signed out: ask.
      this.ctx.waitUntil(this.attach(device));
    };
    upstream.addEventListener("close", ended);
    upstream.addEventListener("error", ended);
  }

  /** Connect a device that stayed connected to a container that is new. */
  private async attach(device: WebSocket): Promise<void> {
    if (this.upstream.has(device) || device.readyState !== WebSocket.OPEN) return;
    try {
      const response = await this.dial(device.deserializeAttachment() as Socket);
      if (response.webSocket) return this.join(device, response.webSocket);
      if (response.status !== 401 && !this.container.running) return;
    } catch {
      if (!this.container.running) return;
    }
    // It connects anew, and learns why it can't.
    device.close(1000);
  }

  override webSocketMessage(device: WebSocket, message: string | ArrayBuffer): void {
    this.upstream.get(device)?.send(message);
  }

  override webSocketClose(device: WebSocket): void {
    this.upstream.get(device)?.close();
    this.upstream.delete(device);
  }

  override webSocketError(device: WebSocket): void {
    this.webSocketClose(device);
  }

  // The owner's page

  async page(origin: string): Promise<"key" | "password" | "ok" | "elsewhere"> {
    if (this.elsewhere(origin)) return "elsewhere";
    if (!(await serverKey(this.env.SLIM_EMAIL_KEY))) return "key";
    return goodPassword(this.env.SETUP_PASSWORD) ? "ok" : "password";
  }

  /** A link that sets the server up, or connects a device. */
  async link(password: string, origin: string, from: string, revokeOthers: boolean): Promise<Connect> {
    const right = this.env.SETUP_PASSWORD;
    if (!goodPassword(right)) return { error: "Set SETUP_PASSWORD first." };
    const wait = this.waitFor(from);
    if (wait > 0) return { error: "Too many wrong tries.", wait };
    // Counted first, so that tries at the same time don't slip through.
    this.countTry(from);
    if (!(await same(password, right))) return { error: "Wrong password." };
    this.tries.delete(from);

    await this.noteUse();
    if (this.ledger.get("origin") !== origin) {
      // Links must name the address that works, and the server learns it when
      // it starts.
      this.ledger.set("origin", origin);
      if (this.container.running) await this.stop();
    }
    try {
      await this.ready();
      const { link, owner } = await this.ask<{ link: string; owner: boolean }>("link", 30 * SECOND, { revokeOthers });
      return { link, setUp: !owner };
    } catch {
      return { error: `The server didn't start: ${this.ledger.get<string>("problem") ?? "try again in a minute"}` };
    }
  }

  // In memory: a restart of this object forgives, but nobody can cause one.
  private tries = new Map<string, { count: number; until: number }>();

  private waitFor(from: string): number {
    return Math.max(0, (this.tries.get(from)?.until ?? 0) - Date.now(), (this.tries.get("")?.until ?? 0) - Date.now());
  }

  private countTry(from: string): void {
    const now = Date.now();
    for (const [address, { until }] of this.tries) if (now - until > HOUR) this.tries.delete(address);
    const count = (this.tries.get(from)?.count ?? 0) + 1;
    this.tries.set(from, { count, until: now + (count < 5 ? 0 : Math.min(2 ** (count - 5) * SECOND, 15 * 60 * SECOND)) });
    // Many addresses together: a second each is no hindrance for the owner.
    if (this.tries.size > 50) this.tries.set("", { count: 0, until: now + SECOND });
  }

  // What the container asks, through `Gateway`

  startOf(lease: string): Start | null {
    return this.ledger.holds(lease) ? this.ledger.get<Start>("start") : null;
  }

  async commit(lease: string, head: Head, clean: boolean): Promise<boolean> {
    const before = this.ledger.get<Head>("head")?.keyring;
    if (!this.ledger.commit(lease, head, clean, Date.now())) return false;
    // For a day when this object's storage is gone.
    if (before !== head.keyring) await this.env.BUCKET.put("keyring.json", head.keyring);
    return true;
  }

  send(lease: string, action: number, generation: number): boolean {
    return this.ledger.send(lease, action, generation, Date.now());
  }

  holds(lease: string): boolean {
    return this.ledger.holds(lease);
  }

  problem(lease: string, text: string): void {
    if (this.ledger.holds(lease)) this.ledger.set("problem", text.slice(0, 500));
  }
}
