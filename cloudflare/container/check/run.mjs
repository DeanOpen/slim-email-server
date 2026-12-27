// Runs the real program with stand-ins for Cloudflare and a mail provider.
//   node cloudflare/container/check/run.mjs --image IMAGE    starts, copies, comes back
//   node cloudflare/container/check/run.mjs --program FILE   that, and sending mail
// The second needs openssl. Nothing leaves this machine.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { Mail } from "./mail.mjs";
import { Worker } from "./worker.mjs";

const [kind, target] = process.argv.slice(2);
assert.ok(["--image", "--program"].includes(kind) && target, "say --image IMAGE or --program FILE");
const image = kind === "--image";
const place = mkdtempSync(join(tmpdir(), "slim-email-check-"));
const worker = new Worker();
// A container reaches this machine by its network address.
await worker.listen(image ? "0.0.0.0" : "127.0.0.1");

const freePort = () =>
  new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });

/** One container's life, with an empty disk. */
class Machine {
  static all = [];

  static async start() {
    const machine = new Machine();
    Machine.all.push(machine);
    [machine.relay, machine.control] = [await freePort(), await freePort()];
    const env = {
      SLIM_EMAIL_KEY: Buffer.alloc(32, 7).toString("base64"),
      SLIM_EMAIL_PUBLIC_URL: "https://mail.example.com",
      SLIM_EMAIL_OPENS_URL: "https://o.example.com",
      SLIM_EMAIL_OPENS_PORT: "0",
      SLIM_EMAIL_GATEWAY: `http://${image ? "gateway.internal" : "127.0.0.1"}:${worker.port}/${worker.begin()}`,
      RUST_LOG: "warn,slim_email_cloudflare=info",
    };
    let command = [target];
    if (image) {
      machine.name = `slim-email-check-${process.pid}-${Machine.all.length}`;
      // Cloudflare's smallest container.
      command = ["docker", "run", "--rm", "--name", machine.name, "--memory", "256m", "--add-host", "gateway.internal:host-gateway"];
      command.push("-p", `127.0.0.1:${machine.relay}:8080`, "-p", `127.0.0.1:${machine.control}:8081`);
      for (const [name, value] of Object.entries(env)) command.push("-e", `${name}=${value}`);
      command.push(target);
    } else {
      Object.assign(env, { SLIM_EMAIL_DATA_DIR: mkdtempSync(join(place, "disk-")), HOME: place, COMAIL_TLS_INSECURE: "1" });
      Object.assign(env, { SLIM_EMAIL_RELAY_PORT: `${machine.relay}`, SLIM_EMAIL_CONTROL_PORT: `${machine.control}` });
    }
    machine.process = spawn(command[0], command.slice(1), { env: image ? process.env : env, stdio: ["ignore", "pipe", "pipe"] });
    machine.log = "";
    for (const stream of [machine.process.stdout, machine.process.stderr]) stream.on("data", (data) => (machine.log += data));
    machine.ended = new Promise((resolve) => machine.process.on("exit", (code) => resolve(code)));
    await until("the server's start", () => machine.ask("ready", false), 60);
    return machine;
  }

  async ask(path, json = true, body = {}) {
    const response = await fetch(`http://127.0.0.1:${this.control}/${path}`, { method: "POST", body: JSON.stringify(body) });
    assert.equal(response.status, 200, path);
    return json ? response.json() : true;
  }

  async request(path, body, token) {
    const headers = { "Content-Type": "application/json", "X-Slim-Email-Client-Ip": "192.0.2.1", ...(token && { Authorization: `Bearer ${token}` }) };
    const response = await fetch(`http://127.0.0.1:${this.relay}${path}`, { method: body ? "POST" : "GET", headers, body: body && JSON.stringify(body) });
    const text = await response.text();
    // The path says enough; an answer may hold a secret.
    assert.ok(response.ok, `${path}: ${response.status}${response.status === 401 ? "" : ` ${text.slice(0, 300)}`}`);
    return text ? JSON.parse(text) : null;
  }

  async link() {
    return new URL((await this.ask("link")).link);
  }

  async kill() {
    if (image) execFileSync("docker", ["kill", this.name], { stdio: "ignore" });
    else this.process.kill("SIGKILL");
    await this.ended;
  }
}

async function until(what, run, seconds) {
  const end = Date.now() + seconds * 1000;
  for (;;) {
    let last;
    try {
      const result = await run();
      if (result) return result;
    } catch (error) {
      last = error;
    }
    if (Date.now() > end) throw new Error(`${what} took too long`, { cause: last });
    await sleep(200);
  }
}

async function basics() {
  let machine = await Machine.start();
  assert.deepEqual(await machine.ask("report"), { owner: false, nextDue: null });
  const link = await machine.link();
  assert.equal(link.searchParams.get("server"), "https://mail.example.com");
  assert.equal(link.searchParams.get("fp"), null, "the certificate is Cloudflare's");
  await machine.kill();
  console.log("ok: starts with an empty disk and gives a link");

  machine = await Machine.start();
  const again = await machine.link();
  assert.ok(link.searchParams.get("id"));
  assert.equal(again.searchParams.get("id"), link.searchParams.get("id"));
  console.log("ok: is the same server after a kill, on another empty disk");

  assert.equal((await machine.ask("stop")).owner, false);
  assert.equal(await machine.ended, 0);
  assert.equal(worker.clean, true);
  machine = await Machine.start();
  if (image) execFileSync("docker", ["stop", machine.name], { stdio: "ignore" });
  else machine.process.kill("SIGTERM");
  await machine.ended;
  assert.equal(worker.clean, true);
  console.log("ok: leaves a whole copy when it is asked to stop, and when the host stops it");

  const old = await Machine.start();
  machine = await Machine.start();
  // Its next copy, which a link needs, is refused.
  await old.ask("link").catch(() => {});
  assert.equal(await old.ended, 3);
  await machine.link();
  console.log("ok: a container that was replaced ends");
  await machine.ask("stop");
  assert.deepEqual(worker.problems, []);
}

async function sending() {
  const [cert, key] = [join(place, "tls.crt"), join(place, "tls.key")];
  execFileSync("openssl", ["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=localhost", "-keyout", key, "-out", cert], { stdio: "ignore" });
  const mail = new Mail();
  await mail.listen({ cert: readFileSync(cert), key: readFileSync(key) });

  let machine = await Machine.start();
  const link = await machine.link();
  const owner = { login: "ann", password: "correct horse battery staple", deviceName: "Laptop" };
  const { token } = await machine.request("/v1/setup", { code: link.searchParams.get("code"), ...owner });
  const rpc = (command, args) => machine.request(`/v1/rpc/${command}`, args, token);
  const account = { email: "ann@example.com", displayName: "Ann", username: "ann", password: "pass" };
  await rpc("add_account_password", { args: { ...account, imapHost: "127.0.0.1", imapPort: mail.imapPort, smtpHost: "127.0.0.1", smtpPort: mail.smtpPort } });
  const accountId = (await rpc("list_accounts", {}))[0].id;

  const schedule = async (subject, seconds, more = {}) => {
    const draft = { accountId, to: [{ name: null, email: "bob@example.com" }], cc: [], bcc: [], subject, bodyText: "Hello", mode: "new", attachments: [], ...more };
    const saved = await rpc("save_draft", { args: draft });
    const sendAt = Date.now() + seconds * 1000;
    await rpc("queue_send", { args: { draftId: saved.draftId ?? saved, sendAt } });
    return sendAt;
  };
  const listed = async (view, subject) => JSON.stringify(await rpc("list_threads", { view })).includes(subject);

  await schedule("Usual", 2);
  await until("the message", () => mail.sent.length === 1, 40);
  assert.equal(worker.sends.length, 1, "it asked first");
  console.log("ok: a message goes out after the copy and the ledger know");

  // Sleep, and wake for a message.
  const at = await schedule("Later", 15);
  const report = await machine.ask("stop");
  assert.equal(report.nextDue, at);
  await sleep(at - Date.now());
  assert.equal(mail.sent.length, 1);
  machine = await Machine.start();
  await machine.ask("check");
  assert.deepEqual(mail.sent, ["Usual", "Later"]);
  console.log("ok: it says when it must wake, and one look then sends the message");

  // The container dies when the mail server has the message, but before anybody
  // could note that.
  mail.onMessage = (subject) => {
    if (subject !== "Unknown") return;
    machine.kill();
    return "no answer";
  };
  await schedule("Unknown", 2);
  await machine.ended;
  machine = await Machine.start();
  await machine.ask("check");
  assert.ok(await listed("outbox", "Unknown"), "held for review");
  assert.deepEqual(mail.sent, ["Usual", "Later", "Unknown"]);
  console.log("ok: killed while sending: held for review, not sent again");

  // It dies between the ledger's note and its answer.
  worker.beforeYes = () => {
    machine.kill();
    return "no answer";
  };
  await schedule("Never left", 2);
  await machine.ended;
  worker.beforeYes = () => {};
  machine = await Machine.start();
  await machine.ask("check");
  assert.ok(await listed("outbox", "Never left"), "held for review");
  assert.equal(mail.sent.length, 3);
  console.log("ok: killed just before sending: held for review");

  // Another container takes over while this one is about to send.
  const old = machine;
  await schedule("Taken over", 6);
  await until("the copy", () => machine.ask("link", false), 5);
  machine = await Machine.start();
  assert.equal(await old.ended, 3);
  await until("the message", () => mail.sent.length === 4, 40);
  await sleep(3000);
  assert.deepEqual(mail.sent, ["Usual", "Later", "Unknown", "Taken over"]);
  assert.equal(worker.sends.filter((send) => send.action === worker.sends.at(-1).action).length, 1);
  console.log("ok: with two containers at once, only the new one sends");

  // Somebody's mail app asked the Worker for the image. The container dies
  // right after it was told.
  await schedule("Tracked", 2, { bodyHtml: "<p>Hello</p>", trackOpens: true });
  await until("the message", () => mail.sent.length === 5, 40);
  // Long lines are broken with "=" at their end.
  const [, name] = mail.messages.at(-1).replaceAll("=\n", "").match(/https:\/\/o\.example\.com\/o\/([0-9a-f]{32})\.gif/);
  const opened = Date.now();
  await machine.ask("opens", true, [
    { token: "f".repeat(32), at: opened },
    { token: name, at: opened },
  ]);
  await machine.kill();
  machine = await Machine.start();
  const list = await rpc("list_threads", { view: "sent" });
  const found = (list.threads ?? list).find((thread) => JSON.stringify(thread).includes("Tracked"));
  const id = found.id ?? found.threadId;
  const tracked = (await rpc("get_thread", { threadId: id })).messages.find((message) => message.subject === "Tracked");
  assert.deepEqual(tracked.opens, { first: opened, last: opened, count: 1 });
  console.log("ok: an open that the Worker noted reaches the message, and stays after a kill");

  await machine.ask("stop");
  for (const [name, content] of worker.objects)
    for (const secret of ["ann@example.com", "Unknown", "Hello", "SQLite format"]) assert.ok(!content.includes(secret), `${secret} is readable in ${name}`);
  console.log(`ok: nothing in the bucket is readable (${worker.objects.size} pieces)`);
  assert.deepEqual(worker.problems, []);
  mail.close();
}

try {
  await basics();
  if (!image) {
    Object.assign(worker, { head: null, clean: false, sends: [] });
    worker.objects.clear();
    await sending();
  }
} catch (error) {
  for (const [at, machine] of Machine.all.entries()) if (machine.log) console.error(`--- container ${at + 1}\n${machine.log.slice(-1500)}`);
  console.error(worker.problems, error);
  process.exitCode = 1;
} finally {
  for (const machine of Machine.all) if (machine.process.exitCode === null && machine.process.signalCode === null) await machine.kill().catch(() => {});
  rmSync(place, { recursive: true, force: true });
}
process.exit();
