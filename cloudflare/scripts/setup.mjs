// Makes a new server's two secrets, shows them once so you can save them, and
// sets them in your Cloudflare account:
//   npm run setup
// Run it after "npm run deploy". It asks before it changes anything.
import { spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { createInterface } from "node:readline/promises";

// For another configuration: npm run setup -- --config FILE
const more = process.argv.slice(2);
const wrangler = (args, input) => spawnSync("npx", ["wrangler", ...args, ...more], { input, encoding: "utf8", stdio: [input ? "pipe" : "inherit", "pipe", "inherit"] });
const listed = wrangler(["secret", "list", "--format", "json"]);
if (listed.status !== 0) {
  console.error("Sign in and deploy first: npx wrangler login, then npm run deploy.");
  process.exit(1);
}
const names = new Set(JSON.parse(listed.stdout).map((secret) => secret.name));
const lines = createInterface({ input: process.stdin, output: process.stdout });
const missing = ["SLIM_EMAIL_KEY", "SETUP_PASSWORD"].filter((name) => !names.has(name));
if (!missing.length) console.log("Both secrets are set already.");
for (const name of missing) {
  const value = name === "SLIM_EMAIL_KEY" ? randomBytes(32).toString("base64") : randomBytes(15).toString("base64url");
  console.log(`\n${name}: ${value}`);
  console.log(name === "SLIM_EMAIL_KEY" ? "Locks your mail. Keep it in your password manager." : "You type this on your server's page. Keep it too.");
  if ((await lines.question("Saved it? Type yes to set it: ")).trim().toLowerCase() !== "yes") {
    console.log("Nothing was changed for this one.");
    continue;
  }
  if (wrangler(["secret", "put", name], value).status !== 0) process.exitCode = 1;
}
lines.close();
if (!process.exitCode) console.log("\nNow open your server's address in a browser. \"npx wrangler deploy\" shows it.");
