// Bans servers from the relay by their public key:
//   npm run ban -- <server key>
//   npm run unban -- <server key>
//   npm run banned

import { execFileSync } from "node:child_process";
import { pathToFileURL } from "node:url";
import { LIST } from "./src/abuse.ts";

/// Runs wrangler and returns what it says. Throws when it fails.
export type Wrangler = (...words: string[]) => string;

const wrangler: Wrangler = (...words) =>
  execFileSync("wrangler", [...words, "--binding", "TOKENS", "--remote"], { encoding: "utf8", stdio: ["inherit", "pipe", "inherit"] });

export function run(action: string | undefined, key: string | undefined, store: Wrangler, today: string): string {
  if (action !== "list" && !/^[0-9a-f]{64}$/.test(key ?? "")) {
    throw new Error("Give the server key from the log: 64 digits and letters from a to f.");
  }
  // Ask first whether there is a list, so that a failed read never looks like
  // an empty one and wipes it.
  const names = JSON.parse(store("kv", "key", "list", "--prefix", LIST)) as { name: string }[];
  const exists = names.some(({ name }) => name === LIST);
  const list: Record<string, string> = exists ? JSON.parse(store("kv", "key", "get", LIST)) : {};
  if (action === "list") {
    const lines = Object.entries(list).map(([key, since]) => `${key} since ${since}`);
    return lines.join("\n") || "Nobody is banned.";
  }
  if (action === "ban") list[key!] ??= today;
  else delete list[key!];
  store("kv", "key", "put", LIST, JSON.stringify(list));
  return `${action === "ban" ? "Banned" : "No longer banned"}: ${key}. The relay knows within about 10 minutes.`;
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  try {
    console.log(run(process.argv[2], process.argv[3], wrangler, new Date().toISOString().slice(0, 10)));
  } catch (error) {
    console.error(error instanceof Error ? error.message : error);
    process.exit(1);
  }
}
