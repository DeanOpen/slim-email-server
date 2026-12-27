import type { Env, Phone } from "./common.ts";

const AES = "AES-GCM";
const text = new TextEncoder();

export function base64url(bytes: Uint8Array): string {
  return btoa(String.fromCharCode(...bytes)).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");
}

/// Reads base64 with either alphabet.
export function bytes(encoded: string): Uint8Array<ArrayBuffer> {
  return Uint8Array.from(atob(encoded.replaceAll("-", "+").replaceAll("_", "/")), (letter) => letter.charCodeAt(0));
}

async function relayKey(env: Env): Promise<CryptoKey> {
  const key = bytes(env.RELAY_KEY ?? "");
  if (key.length !== 32) throw new Error("RELAY_KEY must be 32 bytes as base64");
  return crypto.subtle.importKey("raw", key, AES, false, ["encrypt", "decrypt"]);
}

/// `purpose` must be the same to open it again.
export async function seal(env: Env, purpose: string, content: string): Promise<string> {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const options = { name: AES, iv, additionalData: text.encode(purpose) };
  const sealed = new Uint8Array(await crypto.subtle.encrypt(options, await relayKey(env), text.encode(content)));
  const all = new Uint8Array(12 + sealed.length);
  all.set(iv);
  all.set(sealed, 12);
  return base64url(all);
}

export async function unseal(env: Env, purpose: string, sealed: string): Promise<string | null> {
  const key = await relayKey(env);
  try {
    const all = bytes(sealed);
    const options = { name: AES, iv: all.subarray(0, 12), additionalData: text.encode(purpose) };
    return new TextDecoder().decode(await crypto.subtle.decrypt(options, key, all.subarray(12)));
  } catch {
    return null;
  }
}

/// A phone's address for one server. In another's hands it is worthless.
export function sealAddress(env: Env, serverKey: string, phone: Phone): Promise<string> {
  const kind = phone.platform === "fcm" ? "f" : phone.sandbox ? "s" : "a";
  return seal(env, `address\n${serverKey}`, kind + phone.token);
}

export async function openAddress(env: Env, serverKey: string, address: string): Promise<Phone | null> {
  const opened = await unseal(env, `address\n${serverKey}`, address);
  if (!opened) return null;
  const kind = opened[0];
  return { platform: kind === "f" ? "fcm" : "apns", token: opened.slice(1), sandbox: kind === "s" };
}

/// Whether the holder of the Ed25519 key `serverKey` signed `content`.
export async function verified(serverKey: string, signature: string | null, content: string): Promise<boolean> {
  if (!signature || !/^[0-9a-f]{128}$/.test(signature)) return false;
  try {
    const key = await crypto.subtle.importKey("raw", unhex(serverKey), "Ed25519", false, ["verify"]);
    return await crypto.subtle.verify("Ed25519", key, unhex(signature), text.encode(content));
  } catch {
    // Not a point on the curve.
    return false;
  }
}

function unhex(hex: string): Uint8Array<ArrayBuffer> {
  return Uint8Array.from(hex.match(/../g) ?? [], (pair) => parseInt(pair, 16));
}

/// A signed statement (JWT) for Google (RS256) or Apple (ES256). `pem` is the
/// private key as they give it out.
export async function statement(pem: string, algorithm: "RS256" | "ES256", header: object, claims: object): Promise<string> {
  // Pasted into a form, line breaks may have become \n in letters.
  const key = bytes(pem.replace(/-----[^-]+-----/g, "").replace(/\\n|\s/g, ""));
  const how =
    algorithm === "RS256"
      ? { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }
      : { name: "ECDSA", namedCurve: "P-256", hash: "SHA-256" };
  const signer = await crypto.subtle.importKey("pkcs8", key, how, false, ["sign"]);
  const part = (value: object) => base64url(text.encode(JSON.stringify(value)));
  const content = `${part({ alg: algorithm, ...header })}.${part(claims)}`;
  return `${content}.${base64url(new Uint8Array(await crypto.subtle.sign(how, signer, text.encode(content))))}`;
}

/// Our sign-in at Google or Apple, and until when it can be used (seconds).
export interface SignIn {
  token: string;
  until: number;
}

const memory = new Map<string, SignIn>();

/// The sign-in called `name`, made anew only when the last one has run out:
/// signing costs time, and Apple refuses senders that do it for every message.
export async function signIn(env: Env, name: string, now: number, make: () => Promise<SignIn>): Promise<string> {
  const known = memory.get(name);
  if (known && known.until > now) return known.token;
  // Other instances may have one. Without the store, each makes its own.
  const stored = await env.TOKENS?.get(name).catch(() => null);
  const opened = stored ? await unseal(env, `token\n${name}`, stored) : null;
  const shared = opened ? (JSON.parse(opened) as SignIn) : null;
  if (shared && shared.until > now) {
    memory.set(name, shared);
    return shared.token;
  }
  const made = await make();
  memory.set(name, made);
  const expirationTtl = Math.max(60, made.until - now);
  await env.TOKENS?.put(name, await seal(env, `token\n${name}`, JSON.stringify(made)), { expirationTtl }).catch(() => {});
  return made.token;
}

/// It was refused: make another next time.
export async function forgetSignIn(env: Env, name: string): Promise<void> {
  memory.delete(name);
  await env.TOKENS?.put(name, "-", { expirationTtl: 60 }).catch(() => {});
}
