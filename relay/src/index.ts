// The notification relay: a server that belongs to one person asks it to wake
// that person's phone through Google or Apple. What goes through is encrypted
// for the phone. The relay keeps no mail, no people and no tokens. The format
// is in docs/notifications.md, "Relay on the wire".

import { type Env, type Phone, Failure, answer, unix } from "./common.ts";
import { isBanned, noteFlood } from "./abuse.ts";
import { openAddress, sealAddress, verified } from "./crypto.ts";
import { apple, sendApple } from "./apple.ts";
import { firebase, sendFirebase } from "./firebase.ts";

/// Longest request. The text is always 2,048 bytes long before encryption.
const MOST_BYTES = 8 * 1024;
/// How far the server's clock may be off.
const CLOCK = 5 * 60 * 1000;

/// Requests seen while they are still in time. Only in this instance's memory:
/// a repeat that slips through shows the phone a message it had already.
const seen = new Map<string, number>();

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    try {
      return await route(request, env);
    } catch (error) {
      if (error instanceof Failure) return error.response();
      // The kind only: messages can quote what was sent.
      console.error("failed:", error instanceof Error ? error.name : "unknown");
      return new Failure(503, "unavailable", 60_000).response();
    }
  },
};

async function route(request: Request, env: Env): Promise<Response> {
  const { pathname, host } = new URL(request.url);
  switch (`${request.method} ${pathname}`) {
    case "GET /v1/config":
      return config(env);
    case "POST /v1/register":
      return register(request, env);
    case "POST /v1/push":
      return push(request, env, host);
    default:
      throw new Failure(404, "not_found");
  }
}

function config(env: Env): Response {
  const google = firebase(env);
  const topic = apple(env)?.topic;
  const body = { version: 1, firebase: google?.client ?? null, apple: topic ? { topic } : null };
  return answer(200, body, { "cache-control": "public, max-age=3600" });
}

async function register(request: Request, env: Env): Promise<Response> {
  await limit(env.REGISTER_LIMIT, request.headers.get("cf-connecting-ip") ?? "unknown");
  const body = parse(await read(request));
  const { platform, token, serverKey } = body;
  if (platform !== "fcm" && platform !== "apns") throw new Failure(400, "invalid");
  if (!hex(serverKey, 64) || typeof token !== "string") throw new Failure(400, "invalid");
  const good = platform === "apns" ? /^[0-9a-fA-F]{64,200}$/ : /^[\w:.-]{10,1000}$/;
  if (!good.test(token)) throw new Failure(400, "invalid");
  if (await isBanned(env, serverKey)) throw new Failure(403, "banned");
  offered(env, platform);
  const phone: Phone = { platform, token, sandbox: platform === "apns" && body.sandbox === true };
  return answer(200, { address: await sealAddress(env, serverKey, phone) });
}

async function push(request: Request, env: Env, host: string): Promise<Response> {
  const text = await read(request);
  const { address, serverKey, at, id, kind, ciphertext } = parse(text);
  if (
    typeof address !== "string" || !/^[\w-]{1,1500}$/.test(address) ||
    !hex(serverKey, 64) ||
    !hex(id, 32) ||
    typeof at !== "number" ||
    (kind !== "mail" && kind !== "clear" && kind !== "test") ||
    typeof ciphertext !== "string" || !/^[\w-]{1,3000}$/.test(ciphertext)
  ) {
    throw new Failure(400, "invalid");
  }

  const signature = request.headers.get("slim-signature");
  if (!(await verified(serverKey, signature, `slim-relay-push-1\n${host}\n${text}`))) {
    throw new Failure(401, "bad_signature");
  }
  const now = Date.now();
  if (Math.abs(now - at) > CLOCK) throw new Failure(401, "bad_time");
  // Only signed requests count, so nobody can use up another's share.
  if (await isBanned(env, serverKey)) throw new Failure(403, "banned");
  await limit(env.SERVER_LIMIT, serverKey, () => noteFlood(serverKey));
  await limit(env.ADDRESS_LIMIT, address);
  for (const [old, until] of seen) {
    if (until > now) break;
    seen.delete(old);
  }
  const once = signature as string;
  if (seen.has(once)) throw new Failure(409, "repeated");

  const phone = await openAddress(env, serverKey, address);
  if (!phone) throw new Failure(403, "wrong_address");
  offered(env, phone.platform);
  const message = { id, kind, ciphertext } as const;
  await (phone.platform === "apns" ? sendApple(env, phone, message, unix()) : sendFirebase(env, phone, message, unix()));
  // Only what was taken: a failed one may be tried again as it is.
  if (seen.size < 10_000) seen.set(once, now + 2 * CLOCK);
  return new Response(null, { status: 204 });
}

function offered(env: Env, platform: Phone["platform"]): void {
  if (!(platform === "apns" ? apple(env) : firebase(env))) throw new Failure(404, "not_offered");
}

async function limit(limiter: RateLimit | undefined, key: string, over?: () => void): Promise<void> {
  if (!limiter || (await limiter.limit({ key })).success) return;
  over?.();
  throw new Failure(429, "too_many_attempts", 60_000);
}
type RateLimit = NonNullable<Env["SERVER_LIMIT"]>;

async function read(request: Request): Promise<string> {
  if (Number(request.headers.get("content-length") ?? 0) > MOST_BYTES) throw new Failure(413, "too_large");
  const parts: Uint8Array[] = [];
  let length = 0;
  for await (const part of request.body ?? []) {
    length += part.length;
    // The length that was announced can be a lie.
    if (length > MOST_BYTES) throw new Failure(413, "too_large");
    parts.push(part);
  }
  return new Blob(parts as BlobPart[]).text();
}

function parse(text: string): Record<string, unknown> {
  try {
    const body: unknown = JSON.parse(text);
    if (typeof body === "object" && body !== null && !Array.isArray(body)) return body as Record<string, unknown>;
  } catch {
    // Answered below.
  }
  throw new Failure(400, "invalid");
}

function hex(value: unknown, length: number): value is string {
  return typeof value === "string" && value.length === length && /^[0-9a-f]+$/.test(value);
}
