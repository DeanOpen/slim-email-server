// The Worker with a real container, on this machine: npm run test:e2e
// Needs Docker. Nothing leaves the machine.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { rmSync } from "node:fs";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const folder = fileURLToPath(new URL(".", import.meta.url));
const port = 8799;
const base = `http://127.0.0.1:${port}`;
rmSync(`${folder}.wrangler`, { recursive: true, force: true });
const dev = spawn("npx", ["wrangler", "dev", "--port", `${port}`, "--ip", "127.0.0.1"], { cwd: folder, stdio: ["ignore", "pipe", "pipe"], detached: true });
let log = "";
for (const stream of [dev.stdout, dev.stderr]) stream.on("data", (data) => (log += data));

async function until(what, run, seconds) {
  const end = Date.now() + seconds * 1000;
  for (;;) {
    const result = await run().catch(() => null);
    if (result) return result;
    if (Date.now() > end) throw new Error(`${what} took too long`);
    await sleep(500);
  }
}
const get = async (path) => {
  const response = await fetch(base + path);
  return response.ok ? response.json() : null;
};

try {
  await until("the Worker", async () => (await fetch(base)).ok, 300);
  const first = await until("the container", () => get("/v1/x"), 120);
  assert.equal(first.boot.generation, 0);
  assert.equal(first.boot.key, 44);
  assert.equal(first.boot.url, base);
  console.log("ok: a request starts the container, which reaches the Worker and the bucket");

  assert.equal((await get("/v1/count")).count, 1);
  assert.equal((await get("/v1/uncopied")).count, 101);
  await fetch(`${base}/v1/die`).catch(() => {});
  const second = await until("the next container", () => get("/v1/x"), 120);
  assert.equal(second.count, 1);
  assert.equal(second.boot.clean, false);
  console.log("ok: after a kill, a new container has the last copy");

  const page = await fetch(`${base}/connect`, {
    method: "POST",
    headers: { Origin: base, "Content-Type": "application/x-www-form-urlencoded" },
    body: "password=correct+horse+battery",
  });
  assert.match(await page.text(), /slimemail:\/\/pair\?server=/);
  console.log("ok: the page gives a link");

  // A minute without requests, then a last copy; a minute later the next check.
  console.log("waiting for the server to sleep and wake by itself, about 3 minutes");
  await sleep(170_000);
  const third = await until("the container after sleeping", () => get("/v1/x"), 60);
  assert.equal(third.boot.clean, true);
  assert.ok(third.boot.generation >= second.boot.generation + 4, "it woke by itself in between");
  assert.equal(third.count, 1);
  console.log("ok: it slept with a whole copy, and its alarm woke it");
} catch (error) {
  console.error(log.slice(-4000));
  console.error(error);
  process.exitCode = 1;
} finally {
  process.kill(-dev.pid, "SIGINT");
  await sleep(3000);
  try {
    process.kill(-dev.pid, "SIGKILL");
  } catch {}
}
