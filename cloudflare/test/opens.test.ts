import { env, exports } from "cloudflare:workers";
import { reset, runDurableObjectAlarm, runInDurableObject } from "cloudflare:test";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { type Env, NAME } from "../src/env";
import { networkOf, opensAddress } from "../src/opens";
import { resetWorld, world } from "./fake";
import type { TestServer } from "./worker";

const SERVER = "https://mail.example";
const OPENS = "https://o.example";
const token = (count = 0) => count.toString(16).padStart(32, "0");
const bindings = env as unknown as Omit<Env, "SERVER"> & { SERVER: DurableObjectNamespace<TestServer> };
const worker = (exports as unknown as { default: Fetcher }).default;
const stub = () => bindings.SERVER.getByName(NAME);
const inside = <T>(run: (server: TestServer) => T | Promise<T>) => runInDurableObject(stub(), run);
const waiting = () => inside((server) => server.opens.waiting().map((open) => open.token));
const get = (path: string, init?: RequestInit<RequestInitCfProperties>, origin = OPENS) => worker.fetch(origin + path, init);
const settings = (url: string | undefined) =>
  inside((server) => void ((server as unknown as { env: Env }).env = { ...(server as unknown as { env: Env }).env, SLIM_EMAIL_OPENS_URL: url }));

beforeEach(resetWorld);
afterEach(reset);

describe("the image", () => {
  it("is the same for every name, and nobody wakes the server with it", async () => {
    const answers = [];
    for (const name of [token(1), token(2), "nonsense", token(1).toUpperCase().replace("0", "G"), "%2e%2e", ""]) {
      const response = await get(`/o/${name}.gif`);
      answers.push([response.status, [...response.headers].sort(), [...new Uint8Array(await response.arrayBuffer())]]);
    }
    for (const answer of answers) expect(answer).toEqual(answers[0]);
    const [status, headers, bytes] = answers[0] as [number, [string, string][], number[]];
    expect(status).toBe(200);
    expect(Object.fromEntries(headers)).toEqual({
      "cache-control": "no-store",
      "content-length": "43",
      "content-type": "image/gif",
      "x-content-type-options": "nosniff",
    });
    expect([bytes.length, String.fromCharCode(...bytes.slice(0, 6)), bytes.at(-1)]).toEqual([43, "GIF89a", 0x3b]);
    const head = await get(`/o/${token(3)}.gif`, { method: "HEAD" });
    expect([head.status, (await head.arrayBuffer()).byteLength]).toEqual([200, 0]);
    await expect.poll(waiting).toEqual([token(1), token(2), token(3)]);
    expect(world.starts).toBe(0);
  });

  it("is all that its own address answers", async () => {
    await get("/v1/info", {}, SERVER);
    for (const [path, init] of [
      ["/"],
      ["/v1/info"],
      ["/connect"],
      ["/o/"],
      [`/o/${token()}`],
      [`/o/x/${token()}.gif`],
      [`/o/${token()}.gif`, { method: "POST" }],
      ["/connect", { method: "POST", headers: { Origin: OPENS, "Content-Type": "application/x-www-form-urlencoded" }, body: "password=correct+horse+battery" }],
    ] as [string, RequestInit<RequestInitCfProperties>?][]) {
      const response = await get(path, { redirect: "manual", ...init });
      expect([path, response.status, await response.text()]).toEqual([path, 404, ""]);
    }
    expect((await get(`/o/${token()}.gif`, {}, SERVER)).status).toBe(404);
    expect((await get("/v1/info", {}, SERVER)).status).toBe(200);
    expect(await waiting()).toEqual([]);
  });

  it("can share the server's address", async () => {
    // The first address that anyone uses is the server's.
    expect((await get("/v1/info")).status).toBe(200);
    expect((await get("/")).status).toBe(200);
    expect((await get(`/o/${token()}.gif`)).status).toBe(200);
  });
});

describe("opens", () => {
  it("go to the server when it runs anyway, oldest first, once", async () => {
    await get("/v1/info", {}, SERVER);
    await inside((server) => {
      const now = Date.now();
      server.opens.note(token(2), "192.0.2.1", now - 60_000);
      server.opens.note(token(1), "192.0.2.1", now - 120_000);
      // The same minute again.
      server.opens.note(token(2), "192.0.2.2", now - 60_000);
    });
    world.refuseOpens = true;
    await runDurableObjectAlarm(stub());
    expect(await waiting()).toEqual([token(1), token(2)]);
    // Mail goes on without them.
    expect(await inside((server) => server.ledger.get("failures"))).toBeNull();
    world.refuseOpens = false;
    await runDurableObjectAlarm(stub());
    await runDurableObjectAlarm(stub());
    expect(world.opened.map((open) => open.token)).toEqual([token(1), token(2)]);
    expect(await waiting()).toEqual([]);
  });

  it("are limited, for each network and in all", async () => {
    const stored = await inside((server) => {
      const count = () => server.opens.waiting().length;
      const now = Date.now();
      for (let at = 0; at < 200; at++) server.opens.note(token(at), `2001:db8:1:2::${at.toString(16)}`, now);
      const one = count();
      for (let at = 200; at < 400; at++) server.opens.note(token(at), `2001:db8:1:${at.toString(16)}::1`, now);
      const many = count();
      server.opens.note(token(999), "2001:db8:1:2::1", now + 60_000);
      return [one, many, count()];
    });
    expect(stored).toEqual([120, 320, 321]);
  });

  it("are forgotten when tracking is turned off", async () => {
    await get("/v1/info", {}, SERVER);
    await inside((server) => server.opens.note(token(), "192.0.2.1", Date.now()));
    await settings(undefined);
    await runDurableObjectAlarm(stub());
    expect([await waiting(), world.opened]).toEqual([[], []]);
  });
});

describe("the setting", () => {
  it("reaches the server, also one that runs", async () => {
    await get("/v1/info", {}, SERVER);
    const told = () => inside((server) => (server.fake.options as { env: Record<string, string> }).env);
    expect(await told()).toMatchObject({ SLIM_EMAIL_OPENS_URL: OPENS, SLIM_EMAIL_OPENS_PORT: "0", SLIM_EMAIL_PUBLIC_URL: SERVER });
    await runDurableObjectAlarm(stub());
    expect(world.starts).toBe(1);
    await settings("https://other.example");
    await runDurableObjectAlarm(stub());
    expect(world.starts).toBe(2);
    expect((await told()).SLIM_EMAIL_OPENS_URL).toBe("https://other.example");
    expect(world.seen.at(-1)!.clean).toBe(true);
  });

  it("is ignored when it is wrong, so the server still starts", () => {
    const address = (url?: string) => opensAddress({ SLIM_EMAIL_OPENS_URL: url } as Env);
    expect(address("https://o.example/")).toBe("https://o.example");
    for (const wrong of [undefined, "", "o.example", "http://o.example", "https://o.example/x", "https://o.example/?a", "https://a:b@o.example"]) expect(address(wrong)).toBeNull();
  });
});

it("knows the network of an address", () => {
  expect(networkOf("192.0.2.1")).toBe("192.0.2.1");
  for (const [address, network] of [
    ["2001:db8:1:2:3:4:5:6", "2001:db8:1:2"],
    ["2001:0DB8:0001:0002::", "2001:db8:1:2"],
    ["2001:db8::1", "2001:db8:0:0"],
    ["::1", "0:0:0:0"],
  ] as const)
    expect(networkOf(address)).toBe(network);
});
