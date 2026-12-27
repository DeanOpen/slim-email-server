// Asks a running relay whether it works, without a phone:
//   node check.ts https://rpn.slim.email
// It registers a phone that doesn't exist and sends to it. "Gone" is the right
// answer then: Google or Apple accepted our sign-in and looked for the phone.

export {};

const relay = new URL(process.argv[2] ?? "https://rpn.slim.email");
let failed = false;

function say(good: boolean, text: string) {
  failed ||= !good;
  console.log(good ? "ok  " : "FAIL", text);
}

async function ask(path: string, body?: string, headers: Record<string, string> = {}) {
  const response = await fetch(new URL(path, relay), { method: body ? "POST" : "GET", body, headers, redirect: "manual" });
  const text = await response.text();
  try {
    return { status: response.status, json: text ? JSON.parse(text) : {} };
  } catch {
    return { status: response.status, json: {} };
  }
}

const hex = (bytes: ArrayBuffer) => Buffer.from(bytes).toString("hex");
const keys = (await crypto.subtle.generateKey("Ed25519", true, ["sign", "verify"])) as CryptoKeyPair;
const serverKey = hex(await crypto.subtle.exportKey("raw", keys.publicKey));

async function push(address: string, change: object = {}) {
  const id = hex(crypto.getRandomValues(new Uint8Array(16)).buffer);
  const body = JSON.stringify({ address, serverKey, at: Date.now(), id, kind: "test", ciphertext: "A".repeat(2839), ...change });
  const signed = new TextEncoder().encode(`slim-relay-push-1\n${relay.host}\n${body}`);
  return ask("/v1/push", body, { "slim-signature": hex(await crypto.subtle.sign("Ed25519", keys.privateKey, signed)) });
}

const config = await ask("/v1/config");
say(config.status === 200, `it answers (${config.status})`);
const { firebase, apple } = config.json;
console.log("     Android:", firebase ? `Firebase project ${firebase.projectId}` : "not offered");
console.log("     iPhone: ", apple ? `app ${apple.topic}` : "not offered");
say(Boolean(firebase || apple), "it serves some phones");

for (const [platform, offered, token] of [
  ["fcm", firebase, `check:${"A".repeat(140)}`],
  ["apns", apple, "0".repeat(64)],
] as const) {
  const made = await ask("/v1/register", JSON.stringify({ platform, token, serverKey }));
  if (!offered) {
    say(made.status === 404 && made.json.code === "not_offered", `${platform}: it says that it isn't offered`);
    continue;
  }
  say(made.status === 200, `${platform}: a phone can register (${made.status})`);
  if (made.status !== 200) continue;
  const old = await push(made.json.address, { at: Date.now() - 3_600_000 });
  say(old.json.code === "bad_time", `${platform}: an old request is refused (${old.json.code})`);
  const sent = await push(made.json.address);
  say(sent.json.code === "gone", `${platform}: the sign-in works, the phone doesn't exist (${sent.status} ${sent.json.code ?? ""})`);
}
process.exit(failed ? 1 : 0);
