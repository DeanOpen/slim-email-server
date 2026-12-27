import { env, exports } from "cloudflare:workers";
import { reset, runDurableObjectAlarm, runInDurableObject } from "cloudflare:test";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { type Env, NAME } from "../src/env";
import type { Program } from "./fake";
import { resetWorld, world } from "./fake";
import type { TestServer } from "./worker";

const MINUTE = 60_000;
const ORIGIN = "https://mail.example";
const bindings = env as unknown as Omit<Env, "SERVER"> & { SERVER: DurableObjectNamespace<TestServer> };
const worker = (exports as unknown as { default: Fetcher }).default;
const stub = () => bindings.SERVER.getByName(NAME);
const inside = <T>(run: (server: TestServer, state: DurableObjectState) => T | Promise<T>) => runInDurableObject(stub(), run);
const alarmIn = () => inside(async (_, state) => ((await state.storage.getAlarm()) ?? Infinity) - Date.now());
const program = <T>(run: (program: Program, server: TestServer) => T | Promise<T>) => inside((server) => run(server.fake.program!, server));
const ask = (path = "/v1/info", init?: RequestInit<RequestInitCfProperties>) => worker.fetch(`${ORIGIN}${path}`, init);
const connect = (password: string, more: Record<string, string> = {}, headers: Record<string, string> = {}) =>
  worker.fetch(`${ORIGIN}/connect`, {
    method: "POST",
    headers: { Origin: ORIGIN, "Content-Type": "application/x-www-form-urlencoded", ...headers },
    body: new URLSearchParams({ password, ...more }).toString(),
  });

/** A server with an owner and these messages, asleep. */
async function asleep(messages: { id: number; due: number }[] = []): Promise<void> {
  await ask();
  await program(async (program) => {
    program.data = { owner: true, messages: messages.map((message) => ({ ...message, phase: "waiting" as const })) };
    await program.copy();
  });
  await quiet();
  await runDurableObjectAlarm(stub());
  expect(await inside((server) => server.fake.running)).toBe(false);
}

const quiet = () =>
  inside((server) => {
    (server as unknown as { used: number }).used = 0;
  });

beforeEach(resetWorld);
afterEach(reset);

describe("sleep", () => {
  it("starts for a request and passes it on with an address it can trust", async () => {
    const response = await ask("/v1/rpc/x?a=1", {
      method: "POST",
      body: "hello",
      headers: { "CF-Connecting-IP": "203.0.113.9", "X-Slim-Email-Client-Ip": "10.0.0.1", Authorization: "Bearer t" },
    });
    expect(await response.json()).toEqual({ url: "http://mail.example/v1/rpc/x?a=1", ip: "203.0.113.9", token: "Bearer t", body: "hello" });
    await Promise.all([ask(), ask(), ask()]);
    expect(world.starts).toBe(1);
    const left = await alarmIn();
    expect(left).toBeGreaterThan(50_000);
    expect(left).toBeLessThanOrEqual(MINUTE);
  });

  it("stays while devices ask, then leaves a whole copy and sleeps", async () => {
    await ask();
    await program((program) => void (program.data.owner = true));
    await runDurableObjectAlarm(stub());
    expect(await inside((server) => server.fake.running)).toBe(true);
    await quiet();
    await runDurableObjectAlarm(stub());
    expect(await inside((server) => server.fake.running)).toBe(false);
    expect(await alarmIn()).toBeGreaterThan(4.9 * MINUTE);
    await runDurableObjectAlarm(stub());
    expect(world.seen.map((start) => start.clean)).toEqual([false, true]);
  });

  it("doesn't wake again before it has an owner", async () => {
    await ask();
    await quiet();
    await runDurableObjectAlarm(stub());
    expect(await alarmIn()).toBe(Infinity);
  });

  it("wakes for the next scheduled message instead of the next check", async () => {
    await asleep([{ id: 1, due: Date.now() + 2.5 * MINUTE }]);
    const left = await alarmIn();
    expect(left).toBeGreaterThan(2.4 * MINUTE);
    expect(left).toBeLessThanOrEqual(2.5 * MINUTE);
  });

  it("sends what is due when it wakes, once", async () => {
    await asleep([{ id: 1, due: Date.now() + 500 }].map((message) => ({ ...message, due: Date.now() + 3 * MINUTE })));
    await inside(async (server) => {
      // Its time has come.
      const head = server.ledger.get<{ manifest: string }>("head")!;
      const data = await (await bindings.BUCKET.get(head.manifest))!.json<{ messages: { due: number }[] }>();
      data.messages[0]!.due = 0;
      await bindings.BUCKET.put(head.manifest, JSON.stringify(data));
    });
    await runDurableObjectAlarm(stub());
    await runDurableObjectAlarm(stub());
    expect(world.delivered).toEqual([1]);
  });

  it("tries again after a failed start, ever later, and says why", async () => {
    await asleep();
    world.startError = "can't bring the data back";
    await runDurableObjectAlarm(stub());
    expect(await alarmIn()).toBeLessThanOrEqual(MINUTE);
    await runDurableObjectAlarm(stub());
    expect(await alarmIn()).toBeGreaterThan(1.9 * MINUTE);
    expect(await (await connect("correct horse battery")).text()).toContain("can&#39;t bring the data back");
    world.startError = null;
    expect((await ask()).status).toBe(200);
  });

  it("goes over to a new version by itself", async () => {
    await ask();
    await program((_, server) => void (server.fake.images = { server: "image@2" }));
    await runDurableObjectAlarm(stub());
    expect(await inside((server) => [server.fake.running, server.fake.image])).toEqual([true, "image@2"]);
    expect(world.seen.at(-1)!.clean).toBe(true);
  });
});

describe("no message goes out twice", () => {
  for (const [point, delivered, phase] of [
    ["copied", 0, "held"],
    ["asked", 0, "held"],
    ["delivered", 1, "held"],
  ] as const) {
    it(`when the container dies after it ${point === "delivered" ? "handed the message over" : point}`, async () => {
      await ask();
      await program(async (program) => {
        program.data = { owner: true, messages: [{ id: 7, due: 0, phase: "waiting" }] };
        await program.copy();
        world.dieAt = point;
        await program.work().catch(() => {});
      });
      await runDurableObjectAlarm(stub());
      await runDurableObjectAlarm(stub());
      expect(world.delivered.length).toBe(delivered);
      const state = await ask().then(() => program((program) => program.data.messages[0]!.phase));
      expect(state).toBe(phase);
      expect(world.seen.at(-1)!.generation).toBeGreaterThan(1);
    });
  }

  it("when an old container still runs beside its successor", async () => {
    await ask();
    const old = await inside(async (server) => {
      const old = server.fake.program!;
      old.data = { owner: true, messages: [{ id: 7, due: 0, phase: "waiting" }] };
      await old.copy();
      server.fake.kill();
      return old;
    });
    await ask();
    await inside(async (server) => {
      await old.work();
      expect(world.delivered).toEqual([]);
      // Its question alone is refused too.
      const generation = server.ledger.get<{ generation: number }>("head")!.generation;
      const send = await (old as unknown as { post(path: string, body: unknown): Promise<Response> }).post("send", { action: 7, generation });
      expect(send.status).toBe(409);
      const holds = await (old as unknown as { post(path: string, body: unknown): Promise<Response> }).post("holds", null);
      expect(holds.status).toBe(409);
      await server.fake.program!.work();
      expect(world.delivered).toEqual([7]);
    });
  });

  it("when the object's storage is gone and only the bucket is left", async () => {
    await asleep([{ id: 7, due: Date.now() + MINUTE * 3 }]);
    await inside(async (server, state) => {
      state.storage.sql.exec("DELETE FROM state");
      await state.storage.deleteAlarm();
      void server;
    });
    await ask();
    expect(world.seen.at(-1)).toMatchObject({ hold: true, clean: false });
    expect(await program((program) => program.data)).toMatchObject({ owner: true, messages: [{ phase: "held" }] });
  });
});

describe("the container's rights", () => {
  it("ends with its last copy", async () => {
    await ask();
    await inside(async (server) => {
      const program = server.fake.program!;
      const head = (generation: number) => ({ generation, manifest: `manifests/${generation}-x`, keyring: "ring" });
      const { generation } = program;
      const lease = server.ledger.get<string>("lease")!;
      expect(server.ledger.send(lease, 1, generation + 1, 0)).toBe(false);
      expect(server.ledger.commit(lease, head(generation + 2), false, 0)).toBe(false);
      expect(server.ledger.commit(lease, head(generation + 1), true, 0)).toBe(true);
      // The answer got lost, so it asks again.
      expect(server.ledger.commit(lease, head(generation + 1), true, 0)).toBe(true);
      expect(server.ledger.commit(lease, head(generation + 2), false, 0)).toBe(false);
      expect(server.ledger.send(lease, 1, generation, 0)).toBe(false);
    });
  });

  it("covers only its own pieces of the bucket", async () => {
    await ask();
    const call = (path: string, init?: RequestInit) =>
      program((program) => (program as unknown as { gateway: Fetcher }).gateway.fetch(`http://gateway.internal/${path}`, init as never).then((r) => r.status));
    await bindings.BUCKET.put("other/thing", "x");
    for (const path of ["objects/other/thing", "objects/keyring.json", "objects/files/../other/thing", "objects/chunks/%2e%2e/x"]) {
      expect(await call(path), path).toBeGreaterThanOrEqual(400);
    }
    for (const name of ["files/a/b", "files/a/c", "files/ab/c"]) expect(await call(`objects/${name}`, { method: "PUT", body: "x" })).toBe(204);
    expect(await call("delete", { method: "POST", body: JSON.stringify(["files/a/", "other/", "other/thing", "keyring.json"]) })).toBe(204);
    const left = (await bindings.BUCKET.list()).objects.map((object) => object.key).filter((key) => !key.startsWith("manifests/"));
    expect(left).toEqual(["files/ab/c", "keyring.json", "other/thing"]);
  });
});

describe("events", () => {
  it("stay open while the server sleeps", async () => {
    await ask();
    await program((program) => void (program.data.owner = true));
    const response = await ask("/v1/events", { headers: { Upgrade: "websocket", Authorization: "Bearer t" } });
    const socket = response.webSocket!;
    socket.accept();
    const got: unknown[] = [];
    let closed = false;
    socket.addEventListener("message", (event) => got.push(event.data));
    socket.addEventListener("close", () => (closed = true));
    await program((program) => program.sockets[0]!.send("one"));
    await quiet();
    await runDurableObjectAlarm(stub());
    expect(await inside((server) => server.fake.running)).toBe(false);
    await ask();
    await expect.poll(() => program((program) => program.sockets.length)).toBe(1);
    await program((program) => program.sockets[0]!.send("two"));
    await expect.poll(() => got).toEqual(["one", "two"]);
    expect(closed).toBe(false);

    // The device is signed out: the server ends the connection for good.
    world.socketStatus = 401;
    await program((program) => program.sockets[0]!.close(1000));
    await expect.poll(() => closed).toBe(true);
  });
});

describe("the owner's page", () => {
  it("gives a link for the right password only", async () => {
    expect(await (await worker.fetch(`${ORIGIN}/`)).text()).toContain("Setup password");
    expect((await connect("wrong")).status).toBe(403);
    expect(world.starts).toBe(0);
    const page = await connect("correct horse battery");
    const text = await page.text();
    expect(text).toContain("slimemail://setup?server=https://mail.example&#38;id=abc");
    expect(text).toContain("<svg");
    expect(text).not.toContain("fp=");
    expect(page.headers.get("Content-Security-Policy")).toContain("default-src 'none'");
    expect(page.headers.get("Cache-Control")).toBe("no-store");
    expect(await inside((server) => (server.fake.options as { env: Record<string, string> }).env.SLIM_EMAIL_PUBLIC_URL)).toBe(ORIGIN);
  });

  it("slows guessing down, for each address", async () => {
    for (let count = 0; count < 5; count++) await connect("wrong", {}, { "CF-Connecting-IP": "203.0.113.1" });
    expect((await connect("correct horse battery", {}, { "CF-Connecting-IP": "203.0.113.1" })).status).toBe(429);
    expect((await connect("correct horse battery", {}, { "CF-Connecting-IP": "203.0.113.2" })).status).toBe(200);
  });

  it("refuses other sites", async () => {
    expect((await connect("correct horse battery", {}, { Origin: "https://evil.example" })).status).toBe(403);
    expect((await worker.fetch(`${ORIGIN}/connect`, { redirect: "manual" })).status).toBe(303);
    expect((await worker.fetch(`${ORIGIN}/other`)).status).toBe(404);
  });
});
