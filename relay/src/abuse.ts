// Keeping out servers that misuse the relay. A server is known by its public key
// only: there are no accounts.

import type { Env } from "./common.ts";

/// The entry in the store: server keys and since when, as JSON.
export const LIST = "banned";
/// How long an instance goes on with the list it has.
const KEPT = 5 * 60 * 1000;
const MINUTE = 60 * 1000;

let list: Record<string, string> = {};
let nextLook = 0;

export async function isBanned(env: Env, serverKey: string): Promise<boolean> {
  const now = Date.now();
  if (now >= nextLook) {
    // Set first, so that many requests at once make one look.
    nextLook = now + KEPT;
    try {
      const stored = await env.TOKENS?.get(LIST);
      list = stored ? (JSON.parse(stored) as Record<string, string>) : {};
    } catch {
      // Go on with the last known one: notifications don't stop for this.
      console.error("can't read the list of banned servers");
    }
  }
  return Object.hasOwn(list, serverKey);
}

const over = new Map<string, number>();
let nextLine = 0;

/// A server went over its limit. Says who and how often, at most once a minute,
/// so that its key can be banned. Never whom it wrote to, or what.
export function noteFlood(serverKey: string): void {
  const now = Date.now();
  // Keys cost nothing to make; the memory must not fill up with them.
  if (over.has(serverKey) || over.size < 1000) over.set(serverKey, (over.get(serverKey) ?? 0) + 1);
  if (now < nextLine) return;
  nextLine = now + MINUTE;
  const most = [...over].sort((a, b) => b[1] - a[1]).slice(0, 5);
  over.clear();
  console.error("over the limit:", most.map(([key, count]) => `${key} ${count} times`).join(", "));
}
