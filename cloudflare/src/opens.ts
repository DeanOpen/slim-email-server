import type { Env } from "./env";

/**
 * Open tracking: a tiny image that sent messages can carry. The Worker answers
 * for it, so nobody's mail app ever wakes the server. What it stores is handed
 * over when the server runs for another reason.
 *
 * The same answer as the server's own listener gives: `comail_protocol::opens`
 * and the server's src/opens.rs.
 */
const IMAGE = Uint8Array.from(atob("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAICRAEAOw=="), (letter) => letter.charCodeAt(0));
const TOKEN = /^[0-9a-f]{32}$/;

const MINUTE = 60_000;
/** Opens noted in a minute, from one address and in all. */
const MOST_PER_ADDRESS = 120;
const MOST_IN_ALL = 3000;
/** Anyone can make up tokens, and each stored row costs a little. */
const MOST_STORED = 5000;
const AT_ONCE = 500;

export interface Open {
  token: string;
  /** Ms since 1970. */
  at: number;
}

/**
 * The address of the images, or null when there is none. A mistake in it only
 * turns this off: the server wouldn't start with it, and mail comes first.
 */
export function opensAddress(env: Env): string | null {
  const url = env.SLIM_EMAIL_OPENS_URL ? URL.parse(env.SLIM_EMAIL_OPENS_URL) : null;
  if (!url || url.protocol !== "https:" || url.username || url.password) return null;
  return url.pathname === "/" && !url.search && !url.hash ? url.origin : null;
}

/** Whether this asks for an image: its name, which may be nonsense. */
export function imageName(request: Request, url: URL): string | null {
  if (request.method !== "GET" && request.method !== "HEAD") return null;
  return url.pathname.match(/^\/o\/([^/]*)\.gif$/)?.[1] ?? null;
}

export function isToken(name: string): boolean {
  return TOKEN.test(name);
}

/** Known, unknown or nonsense: always the same. */
export function image(): Response {
  return new Response(IMAGE, {
    headers: { "Content-Type": "image/gif", "Content-Length": `${IMAGE.length}`, "Cache-Control": "no-store", "X-Content-Type-Options": "nosniff" },
  });
}

export function nothing(): Response {
  return new Response(null, { status: 404 });
}

/** The opens that wait for the server. Addresses are only counted, in memory. */
export class Opens {
  private since = 0;
  private all = 0;
  private byAddress = new Map<string, number>();
  /** Counted once: reading every row for every open would cost more than opens do. */
  private stored: number;

  constructor(private sql: SqlStorage) {
    // One row per message and minute.
    sql.exec("CREATE TABLE IF NOT EXISTS opens(token TEXT NOT NULL, minute INTEGER NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (token, minute)) WITHOUT ROWID");
    this.stored = this.count();
  }

  private count(): number {
    return this.sql.exec<{ stored: number }>("SELECT count(*) AS stored FROM opens").one().stored;
  }

  note(token: string, from: string, now: number): void {
    if (!isToken(token) || !this.allows(from, now) || this.stored >= MOST_STORED) return;
    const added = this.sql.exec("INSERT OR IGNORE INTO opens VALUES (?, ?, ?) RETURNING 1", token, Math.floor(now / MINUTE), now).toArray();
    this.stored += added.length;
  }

  private allows(from: string, now: number): boolean {
    if (now - this.since >= MINUTE) this.forget(now);
    if (this.all >= MOST_IN_ALL) return false;
    const network = networkOf(from);
    const count = this.byAddress.get(network) ?? 0;
    if (count >= MOST_PER_ADDRESS) return false;
    this.byAddress.set(network, count + 1);
    this.all++;
    return true;
  }

  private forget(now: number): void {
    this.since = now;
    this.all = 0;
    this.byAddress.clear();
  }

  /** The oldest that wait. */
  waiting(): Open[] {
    return this.sql.exec<{ token: string; at: number }>("SELECT token, at FROM opens ORDER BY at LIMIT ?", AT_ONCE).toArray();
  }

  /** The server has them, and a copy of them. */
  handedOver(opens: Open[]): void {
    for (const { token, at } of opens) this.sql.exec("DELETE FROM opens WHERE token = ? AND minute = ?", token, Math.floor(at / MINUTE));
    this.stored = this.count();
  }

  clear(): void {
    if (this.stored) this.sql.exec("DELETE FROM opens");
    this.stored = 0;
  }
}

/** One customer has a whole network of IPv6 addresses: the first four groups. */
export function networkOf(address: string): string {
  if (!address.includes(":")) return address;
  const [before = "", after] = address.split("::");
  const groups = before ? before.split(":") : [];
  if (after !== undefined) {
    const rest = after ? after.split(":") : [];
    while (groups.length + rest.length < 8) groups.push("0");
    groups.push(...rest);
  }
  return groups
    .slice(0, 4)
    .map((group) => group.toLowerCase().replace(/^0+(?=.)/, ""))
    .join(":");
}
