import assert from "node:assert/strict";
import { generateKeyPairSync, sign, verify } from "node:crypto";
import { beforeEach, mock, test } from "node:test";
import { run } from "../ban.ts";
import type { Env } from "../src/common.ts";
import relay from "../src/index.ts";

const google = generateKeyPairSync("rsa", { modulusLength: 2048 });
const apple = generateKeyPairSync("ec", { namedCurve: "P-256" });
const pem = { type: "pkcs8", format: "pem" } as const;
const FCM = `phone:${"a".repeat(150)}`;
const APNS = "ab".repeat(32);
const CIPHERTEXT = "Zm9v".repeat(700);
const START = Date.parse("2027-01-10T12:00:00Z");

/// A person's server.
function server() {
  const pair = generateKeyPairSync("ed25519");
  const serverKey = pair.publicKey.export({ type: "spki", format: "der" }).subarray(-32).toString("hex");
  return { serverKey, sign: (text: string) => sign(null, Buffer.from(text), pair.privateKey).toString("hex") };
}

function store() {
  const values = new Map<string, string>();
  return { values, get: async (name: string) => values.get(name) ?? null, put: async (name: string, value: string) => void values.set(name, value) };
}

let number = 0;
/// Each relay has accounts of its own, so no sign-in is left from another test.
function android(): Partial<Env> {
  const account = {
    project_id: "my-relay",
    client_email: `relay-${++number}@my-relay.example`,
    private_key: google.privateKey.export(pem),
  };
  return {
    FIREBASE_SERVICE_ACCOUNT: JSON.stringify(account),
    FIREBASE_PROJECT_ID: "my-relay",
    FIREBASE_APP_ID: "1:123:android:abc",
    FIREBASE_API_KEY: "AIza",
  };
}
function iphone(): Partial<Env> {
  return { APNS_KEY: apple.privateKey.export(pem) as string, APNS_KEY_ID: `KEY${++number}`, APNS_TEAM_ID: "TEAM", APNS_TOPIC: "app.example" };
}
function environment(...parts: Partial<Env>[]): Env {
  return Object.assign({ RELAY_KEY: Buffer.alloc(32, 7).toString("base64"), TOKENS: store() }, ...parts);
}

/// What was asked of Google and Apple, and what they say next.
let asked: { url: string; headers: Headers; body: string }[] = [];
let next: Response[] = [];
const logged: string[] = [];
mock.method(console, "error", (...words: unknown[]) => void logged.push(words.join(" ")));
mock.method(globalThis, "fetch", async (url: string, options: RequestInit) => {
  asked.push({ url, headers: new Headers(options.headers), body: String(options.body) });
  assert.equal(options.redirect, "manual");
  if (url === "https://oauth2.googleapis.com/token") return Response.json({ access_token: "ya29", expires_in: 3599 });
  return next.shift() ?? Response.json({});
});
const sends = () => asked.filter(({ url }) => !url.includes("oauth2"));

beforeEach(() => {
  asked = [];
  next = [];
  mock.timers.reset();
  mock.timers.enable({ apis: ["Date"], now: START });
});

async function ask(env: Env, method: string, path: string, body?: string, headers = {}) {
  const response = await relay.fetch(new Request(`https://relay.example${path}`, { method, body: body ?? null, headers }), env);
  const text = await response.text();
  return { status: response.status, body: text ? JSON.parse(text) : null };
}

async function register(env: Env, serverKey: string, phone: object = { platform: "fcm", token: FCM }) {
  return ask(env, "POST", "/v1/register", JSON.stringify({ serverKey, ...phone }));
}

function push(env: Env, from: ReturnType<typeof server>, address: string, change: object = {}, host = "relay.example") {
  const all = { address, serverKey: from.serverKey, at: Date.now(), id: "0f".repeat(16), kind: "mail", ciphertext: CIPHERTEXT, ...change };
  const body = JSON.stringify(all);
  return ask(env, "POST", "/v1/push", body, { "slim-signature": from.sign(`slim-relay-push-1\n${host}\n${body}`) });
}

test("the app learns the public values and nothing else", async () => {
  const both = await ask(environment(android(), iphone()), "GET", "/v1/config");
  assert.deepEqual(both.body, {
    version: 1,
    firebase: { projectId: "my-relay", appId: "1:123:android:abc", apiKey: "AIza", senderId: "123" },
    apple: { topic: "app.example" },
  });
});

test("Google and Apple are each optional", async () => {
  const { serverKey } = server();
  for (const [env, good, bad] of [
    [environment(android()), { platform: "fcm", token: FCM }, { platform: "apns", token: APNS }],
    [environment(iphone()), { platform: "apns", token: APNS }, { platform: "fcm", token: FCM }],
  ] as const) {
    assert.equal((await register(env, serverKey, good)).status, 200);
    const refused = await register(env, serverKey, bad);
    assert.deepEqual([refused.status, refused.body.code], [404, "not_offered"]);
    const config = (await ask(env, "GET", "/v1/config")).body;
    assert.equal([config.firebase, config.apple].filter(Boolean).length, 1);
  }
  // Values of one project with the secret of another would never work.
  const mixed = environment(android(), { FIREBASE_PROJECT_ID: "another" });
  assert.equal((await ask(mixed, "GET", "/v1/config")).body.firebase, null);
});

test("a message goes to Google encrypted, urgent and without a collapse key", async () => {
  const [env, mine] = [environment(android()), server()];
  const { address } = (await register(env, mine.serverKey)).body;
  assert.match(address, /^[\w-]{1,1500}$/);
  assert.ok(!Buffer.from(address, "base64url").toString("latin1").includes(FCM));
  assert.equal((await push(env, mine, address)).status, 204);
  const [first] = sends();
  assert.equal(first!.url, "https://fcm.googleapis.com/v1/projects/my-relay/messages:send");
  assert.equal(first!.headers.get("authorization"), "Bearer ya29");
  assert.deepEqual(JSON.parse(first!.body), {
    message: { token: FCM, data: { c: CIPHERTEXT }, android: { priority: "HIGH", ttl: "86400s" } },
  });
  await push(env, mine, address, { kind: "clear" });
  await push(env, mine, address, { kind: "test" });
  const settings = sends().slice(1).map(({ body }) => JSON.parse(body).message.android);
  assert.deepEqual(settings, [{ priority: "NORMAL", ttl: "86400s" }, { priority: "HIGH", ttl: "300s" }]);
});

test("Google's sign-in is signed once, shared, sealed and renewed in time", async () => {
  const [env, mine] = [environment(android()), server()];
  const { address } = (await register(env, mine.serverKey)).body;
  await push(env, mine, address);
  await push(env, mine, address, { id: "1f".repeat(16) });
  const signIns = () => asked.filter(({ url }) => url.includes("oauth2"));
  assert.equal(signIns().length, 1);
  const assertion = new URLSearchParams(signIns()[0]!.body).get("assertion")!;
  const [head, claims, signature] = assertion.split(".") as [string, string, string];
  assert.ok(verify("sha256", Buffer.from(`${head}.${claims}`), google.publicKey, Buffer.from(signature, "base64url")));
  assert.equal(JSON.parse(Buffer.from(claims, "base64url").toString()).scope, "https://www.googleapis.com/auth/firebase.messaging");
  const kept = [...(env.TOKENS as ReturnType<typeof store>).values.values()];
  assert.ok(kept.length === 1 && !kept[0]!.includes("ya29"));

  mock.timers.setTime(START + 56 * 60 * 1000);
  await push(env, mine, address);
  assert.equal(signIns().length, 2);
  // Refused all the same: the next message signs in again.
  next = [new Response("{}", { status: 401 })];
  assert.equal((await push(env, mine, address, { id: "2f".repeat(16) })).status, 503);
  assert.equal((await push(env, mine, address, { id: "3f".repeat(16) })).status, 204);
  assert.equal(signIns().length, 3);
});

test("a message goes to Apple as an alert, and taking one back in the background", async () => {
  const [env, mine] = [environment(iphone()), server()];
  const { address } = (await register(env, mine.serverKey, { platform: "apns", token: APNS })).body;
  assert.equal((await push(env, mine, address)).status, 204);
  assert.equal((await push(env, mine, address, { kind: "clear" })).status, 204);
  const [mail, clear] = sends();
  assert.equal(mail!.url, `https://api.push.apple.com/3/device/${APNS}`);
  const header = (name: string) => [mail, clear].map((sent) => sent!.headers.get(name));
  assert.deepEqual(header("apns-push-type"), ["alert", "background"]);
  assert.deepEqual(header("apns-priority"), ["10", "5"]);
  assert.deepEqual(header("apns-topic"), ["app.example", "app.example"]);
  assert.equal(mail!.headers.get("apns-collapse-id"), "0f".repeat(16));
  assert.equal(JSON.parse(mail!.body).aps["mutable-content"], 1);
  assert.equal(JSON.parse(mail!.body).c, CIPHERTEXT);
  assert.ok(Buffer.byteLength(mail!.body) <= 4096);
  // One statement for both, which Apple can check.
  const [one, two] = header("authorization") as [string, string];
  assert.equal(one, two);
  const [head, claims, signature] = one.slice("bearer ".length).split(".") as [string, string, string];
  const key = { key: apple.publicKey, dsaEncoding: "ieee-p1363" } as const;
  assert.ok(verify("sha256", Buffer.from(`${head}.${claims}`), key, Buffer.from(signature, "base64url")));

  const test = (await register(env, mine.serverKey, { platform: "apns", token: APNS, sandbox: true })).body;
  await push(env, mine, test.address);
  assert.ok(sends()[2]!.url.startsWith("https://api.sandbox.push.apple.com/"));
});

test("only the server the phone chose can reach it", async () => {
  const [env, mine, thief] = [environment(android()), server(), server()];
  const { address } = (await register(env, mine.serverKey)).body;
  const code = async (answer: ReturnType<typeof push>) => [(await answer).status, (await answer).body?.code];
  assert.deepEqual(await code(push(env, thief, address)), [403, "wrong_address"]);
  // Another's name with an own signature.
  assert.deepEqual(await code(push(env, thief, address, { serverKey: mine.serverKey })), [401, "bad_signature"]);
  // Signed for another relay.
  assert.deepEqual(await code(push(env, mine, address, {}, "other.example")), [401, "bad_signature"]);
  const elsewhere = { ...env, RELAY_KEY: Buffer.alloc(32, 8).toString("base64") };
  assert.deepEqual(await code(push(elsewhere, mine, address)), [403, "wrong_address"]);
  for (const minutes of [-6, 6]) {
    assert.deepEqual(await code(push(env, mine, address, { at: Date.now() + minutes * 60_000 })), [401, "bad_time"]);
  }
  assert.equal(sends().length, 0);
  // The very same request a second time.
  assert.equal((await push(env, mine, address)).status, 204);
  assert.deepEqual(await code(push(env, mine, address)), [409, "repeated"]);
  assert.equal(sends().length, 1);
});

test("dead phones, trouble and mistakes get different answers", async () => {
  const [env, mine] = [environment(android(), iphone()), server()];
  const to = {
    fcm: (await register(env, mine.serverKey)).body.address,
    apns: (await register(env, mine.serverKey, { platform: "apns", token: APNS })).body.address,
  };
  let id = 0;
  for (const [platform, status, body, wanted, code] of [
    ["fcm", 404, { error: { details: [{ errorCode: "UNREGISTERED" }] } }, 410, "gone"],
    ["fcm", 403, { error: { details: [{ errorCode: "SENDER_ID_MISMATCH" }] } }, 410, "gone"],
    ["fcm", 400, { error: { details: [{ fieldViolations: [{ field: "message.token" }] }] } }, 410, "gone"],
    ["fcm", 400, { error: { message: "something else" } }, 400, "invalid"],
    ["fcm", 403, { error: { status: "PERMISSION_DENIED" } }, 503, "unavailable"],
    ["fcm", 429, {}, 503, "unavailable"],
    ["apns", 410, { reason: "Unregistered" }, 410, "gone"],
    ["apns", 400, { reason: "BadDeviceToken" }, 410, "gone"],
    ["apns", 400, { reason: "BadPriority" }, 400, "invalid"],
    ["apns", 403, { reason: "InvalidProviderToken" }, 503, "unavailable"],
    ["apns", 500, {}, 503, "unavailable"],
  ] as const) {
    next = [Response.json(body, { status, headers: { "retry-after": "120" } })];
    const answer = await push(env, mine, to[platform], { id: (++id).toString(16).padStart(32, "0") });
    assert.deepEqual([answer.status, answer.body.code], [wanted, code], `${platform} ${status}`);
    if (wanted === 503) assert.equal(answer.body.retryAfterMs, 120_000);
  }
  // Taken after all: a failed request isn't a repeated one.
  next = [new Response("{}", { status: 503 })];
  const same = { id: "ee".repeat(16) };
  assert.equal((await push(env, mine, to.fcm, same)).status, 503);
  assert.equal((await push(env, mine, to.fcm, same)).status, 204);
  for (const secret of [FCM, APNS, CIPHERTEXT, to.fcm, to.apns, mine.serverKey, "ya29"]) {
    assert.ok(!logged.some((line) => line.includes(secret)), "a secret in the log");
  }
});

test("odd requests are refused before anything is sent", async () => {
  const [env, mine] = [environment(android()), server()];
  const { address } = (await register(env, mine.serverKey)).body;
  for (const body of ["", "x", "[]", "null", "{}"]) {
    assert.equal((await ask(env, "POST", "/v1/push", body)).status, 400, body);
    assert.equal((await ask(env, "POST", "/v1/register", body)).status, 400, body);
  }
  for (const change of [{ kind: "x" }, { id: "x" }, { at: "now" }, { ciphertext: "a b" }, { ciphertext: "a".repeat(3001) }, { address: "../x" }]) {
    assert.equal((await push(env, mine, address, change)).status, 400, JSON.stringify(change).slice(0, 40));
  }
  assert.equal((await push(env, mine, address, { more: "a".repeat(9000) })).status, 413);
  for (const phone of [{ platform: "x", token: FCM }, { platform: "fcm", token: "a/../b?c=dddddd" }, { platform: "apns", token: "../../x" }]) {
    assert.equal((await register(env, mine.serverKey, phone)).status, 400);
  }
  assert.equal((await register(env, "x")).status, 400);
  assert.equal((await ask(env, "GET", "/")).status, 404);
  assert.equal(sends().length, 0);
});

test("limits count per visitor, server and phone, and only signed requests", async () => {
  const keys: string[] = [];
  const limiter = (allowed: number) => ({ limit: async ({ key }: { key: string }) => (keys.push(key), { success: allowed-- > 0 }) });
  const env = environment(android(), { REGISTER_LIMIT: limiter(1), SERVER_LIMIT: limiter(2), ADDRESS_LIMIT: limiter(1) });
  const [mine, thief] = [server(), server()];
  const { address } = (await register(env, mine.serverKey)).body;
  assert.equal((await register(env, mine.serverKey)).status, 429);
  keys.length = 0;
  await push(env, thief, address, { serverKey: mine.serverKey });
  assert.deepEqual(keys, []);
  assert.equal((await push(env, mine, address)).status, 204);
  const refused = await push(env, mine, address, { id: "1f".repeat(16) });
  assert.deepEqual([refused.status, refused.body.code, refused.body.retryAfterMs], [429, "too_many_attempts", 60_000]);
  assert.deepEqual(keys, [mine.serverKey, address, mine.serverKey, address]);
});

test("a banned server is refused, also while the store is away", async () => {
  const [env, bad, good] = [environment(android()), server(), server()];
  const DAY = 24 * 60 * 60 * 1000;
  // Other tests have looked at the list already.
  mock.timers.setTime(START + DAY);
  const to = { bad: (await register(env, bad.serverKey)).body.address, good: (await register(env, good.serverKey)).body.address };
  assert.equal((await push(env, bad, to.bad)).status, 204);

  const tokens = env.TOKENS as ReturnType<typeof store>;
  tokens.values.set("banned", JSON.stringify({ [bad.serverKey]: "2027-01-11" }));
  let reads = 0;
  let away = false;
  env.TOKENS = {
    ...tokens,
    get: async (name: string) => {
      if (name === "banned" && ++reads && away) throw new Error("away");
      return tokens.get(name);
    },
  };
  mock.timers.setTime(START + DAY + 6 * 60_000);
  asked = [];
  for (const id of ["1f", "2f", "3f"]) {
    const refused = await push(env, bad, to.bad, { id: id.repeat(16) });
    assert.deepEqual([refused.status, refused.body.code], [403, "banned"]);
  }
  assert.equal((await register(env, bad.serverKey)).body.code, "banned");
  assert.equal(sends().length, 0);
  assert.equal(reads, 1, "it is kept in memory");
  assert.equal((await push(env, good, to.good)).status, 204);
  // Someone else naming the key learns nothing about it here.
  assert.equal((await push(env, good, to.bad, { serverKey: bad.serverKey })).body.code, "bad_signature");

  away = true;
  mock.timers.setTime(START + DAY + 12 * 60_000);
  assert.equal((await push(env, bad, to.bad)).body.code, "banned");
  assert.equal((await push(env, good, to.good)).status, 204);
  assert.equal(reads, 2);

  away = false;
  tokens.values.set("banned", "{}");
  mock.timers.setTime(START + DAY + 18 * 60_000);
  assert.equal((await push(env, bad, to.bad)).status, 204);
});

test("the log names a server that floods, once a minute, and nothing else", async () => {
  const none = { limit: async () => ({ success: false }) };
  const [env, mine] = [environment(android(), { SERVER_LIMIT: none }), server()];
  const { address } = (await register(env, mine.serverKey)).body;
  const later = START + 2 * 24 * 60 * 60 * 1000;
  const lines = () => logged.filter((line) => line.includes(mine.serverKey));
  mock.timers.setTime(later);
  for (let count = 0; count < 5; count++) assert.equal((await push(env, mine, address)).status, 429);
  assert.deepEqual(lines(), [`over the limit: ${mine.serverKey} 1 times`]);
  mock.timers.setTime(later + 61_000);
  await push(env, mine, address);
  assert.equal(lines()[1], `over the limit: ${mine.serverKey} 5 times`);
  assert.equal(lines().length, 2);
  for (const secret of [FCM, CIPHERTEXT, address]) assert.ok(!logged.some((line) => line.includes(secret)));
});

test("banning by hand changes one entry and never wipes the list", () => {
  const [one, two] = ["a".repeat(64), "b".repeat(64)];
  let stored: string | undefined;
  let broken = false;
  const wrangler = (...words: string[]) => {
    if (words[2] === "list") return JSON.stringify(stored === undefined ? [] : [{ name: "banned" }]);
    if (broken) throw new Error("no connection");
    if (words[2] === "put") stored = words[4];
    return stored ?? "";
  };
  const act = (action: string, key?: string) => run(action, key, wrangler, "2027-01-10");
  assert.equal(act("list"), "Nobody is banned.");
  act("ban", one);
  act("ban", two);
  assert.equal(act("list"), `${one} since 2027-01-10\n${two} since 2027-01-10`);
  act("unban", one);
  assert.equal(act("list"), `${two} since 2027-01-10`);
  broken = true;
  assert.throws(() => act("ban", one), /no connection/);
  assert.deepEqual(JSON.parse(stored!), { [two]: "2027-01-10" });
  for (const key of [undefined, "", "x", one.toUpperCase(), `${one}0`]) assert.throws(() => act("ban", key), /server key/);
});
