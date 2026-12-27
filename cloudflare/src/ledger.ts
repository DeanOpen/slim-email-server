/** The generation of the copy in the bucket that counts. */
export interface Head {
  generation: number;
  manifest: string;
  keyring: string;
}

export interface Start {
  head: Head | null;
  /** The last run ended with a complete copy, so nothing was lost. */
  clean: boolean;
  /** The copy may be older than mail that went out: send nothing by itself. */
  hold: boolean;
}

/**
 * What must outlive a container: which copy counts, who may change it, and
 * which messages were on their way out. Durable Object storage confirms every
 * write before an answer leaves, and there is only one of it.
 */
export class Ledger {
  constructor(private storage: DurableObjectStorage) {
    storage.sql.exec("CREATE TABLE IF NOT EXISTS state(name TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID");
    storage.sql.exec(
      "CREATE TABLE IF NOT EXISTS sends(action INTEGER NOT NULL, generation INTEGER NOT NULL, lease TEXT NOT NULL, at INTEGER NOT NULL)",
    );
  }

  get<T>(name: string): T | null {
    const row = this.storage.sql.exec<{ value: string }>("SELECT value FROM state WHERE name = ?", name).toArray()[0];
    return row ? JSON.parse(row.value) : null;
  }

  set(name: string, value: unknown): void {
    if (value === null) this.storage.sql.exec("DELETE FROM state WHERE name = ?", name);
    else this.storage.sql.exec("INSERT OR REPLACE INTO state VALUES (?, ?)", name, JSON.stringify(value));
  }

  /**
   * A new container takes over. From now on the one before it can neither
   * change the copy nor send, even if it still runs somewhere.
   */
  begin(lease: string, found: Head | null): Start {
    return this.storage.transactionSync(() => {
      let head = this.get<Head>("head");
      const clean = head !== null && this.get("clean") === true;
      // This storage is new, but the bucket has a copy: what went out since it
      // was made is unknown.
      let hold = this.get("hold") === true || (head === null && found !== null);
      if (head === null && found !== null) {
        head = found;
        this.set("head", head);
      }
      // Can't happen while the rule in `send` holds.
      hold ||= this.storage.sql.exec("SELECT 1 FROM sends WHERE generation > ?", head?.generation ?? 0).toArray().length > 0;
      this.set("hold", hold || null);
      this.set("clean", null);
      this.set("lease", lease);
      return { head, clean, hold };
    });
  }

  holds(lease: string): boolean {
    return this.get("lease") === lease;
  }

  /** False: another container took over, and the caller must stop. */
  commit(lease: string, head: Head, clean: boolean, now: number): boolean {
    return this.storage.transactionSync(() => {
      const current = this.get<Head>("head");
      const again = current?.generation === head.generation && current.manifest === head.manifest;
      if (again && this.get("ended") === lease) return true;
      if (!this.holds(lease)) return false;
      if (!again && head.generation !== (current?.generation ?? 0) + 1) return false;
      this.set("head", head);
      this.set("copied", now);
      // The copy now says itself what is held.
      this.set("hold", null);
      if (clean) {
        this.set("clean", true);
        this.set("ended", lease);
        // Nothing may follow a last copy.
        this.set("lease", null);
      }
      return true;
    });
  }

  /**
   * A message is about to go out. Only yes if this container still counts and
   * the copy says already that the message is on its way: then every later
   * container finds it there and holds it for review instead of sending it
   * again.
   */
  send(lease: string, action: number, generation: number, now: number): boolean {
    return this.storage.transactionSync(() => {
      const head = this.get<Head>("head");
      if (!this.holds(lease) || !head || head.generation < generation) return false;
      this.storage.sql.exec("DELETE FROM sends WHERE at < ?", now - 30 * 24 * 60 * 60 * 1000);
      this.storage.sql.exec("INSERT INTO sends VALUES (?, ?, ?, ?)", action, generation, lease, now);
      return true;
    });
  }
}
