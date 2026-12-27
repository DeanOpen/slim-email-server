// Stands in for the real program in a real container, to test what only a
// container can show: its start and end, its ports, and its way to the Worker.
import { createServer } from "node:http";
import { randomUUID } from "node:crypto";

const gateway = "http://gateway.internal";
const post = (path, body = null) => fetch(`${gateway}/${path}`, { method: "POST", body: JSON.stringify(body) });
const start = await (await post("start")).json();
let generation = start.head?.generation ?? 0;
let data = { owner: true, count: 0 };
if (start.head) data = await (await fetch(`${gateway}/objects/${start.head.manifest}`)).json();
const boot = { hold: start.hold, clean: start.clean, generation, key: (process.env.SLIM_EMAIL_KEY ?? "").length, url: process.env.SLIM_EMAIL_PUBLIC_URL };

async function copy(clean = false) {
  const manifest = `manifests/${String(++generation).padStart(12, "0")}-${randomUUID()}`;
  await fetch(`${gateway}/objects/${manifest}`, { method: "PUT", body: JSON.stringify(data) });
  if ((await post("commit", { head: { generation, manifest, keyring: "ring" }, clean })).status !== 204) process.exit(3);
}
await copy();

createServer(async (request, response) => {
  const url = new URL(request.url, "http://container");
  if (url.pathname === "/v1/count") {
    data.count++;
    await copy();
  }
  if (url.pathname === "/v1/uncopied") data.count += 100;
  if (url.pathname === "/v1/die") process.kill(process.pid, "SIGKILL");
  response.end(JSON.stringify({ ...data, boot, ip: request.headers["x-slim-email-client-ip"] }));
}).listen(8080);
createServer(async (request, response) => {
  const report = { owner: data.owner, nextDue: null };
  if (request.url === "/link") Object.assign(report, { link: `slimemail://pair?server=${process.env.SLIM_EMAIL_PUBLIC_URL}` });
  if (request.url === "/stop") {
    await copy(true);
    response.end(JSON.stringify(report), () => setTimeout(() => process.exit(0), 100));
    return;
  }
  response.end(JSON.stringify(report));
}).listen(8081);
