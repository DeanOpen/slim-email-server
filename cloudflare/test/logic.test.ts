import { describe, expect, it } from "vitest";
import { interval, NOT_WORTH_SLEEPING, QUIET, retryAt, stayUntil, WATCH, wakeAt } from "../src/schedule";
import { goodPassword, serverKey } from "../src/secrets";

const MINUTE = 60_000;
const now = 1_000 * MINUTE;
const plan = { instant: false, interval: 5 * MINUTE, due: null as number | null, used: 0 };

describe("schedule", () => {
  it("wakes for whatever comes first", () => {
    expect(wakeAt(plan, now)).toBe(now + 5 * MINUTE);
    expect(wakeAt({ ...plan, due: now + MINUTE }, now)).toBe(now + MINUTE);
    expect(wakeAt({ ...plan, due: now + 60 * MINUTE }, now)).toBe(now + 5 * MINUTE);
    // Overdue, though it was just tried: soon, but not in a tight loop.
    expect(wakeAt({ ...plan, due: now - MINUTE }, now)).toBe(now + MINUTE);
  });

  it("stays for devices and for what comes soon", () => {
    expect(stayUntil(plan, now)).toBeNull();
    expect(stayUntil({ ...plan, used: now - 10_000 }, now)).toBe(now - 10_000 + QUIET);
    expect(stayUntil({ ...plan, due: now + NOT_WORTH_SLEEPING - 1 }, now)).toBeGreaterThan(now);
    expect(stayUntil({ ...plan, due: now + 2 * NOT_WORTH_SLEEPING }, now)).toBeNull();
    expect(stayUntil({ ...plan, instant: true }, now)).toBe(now + WATCH);
  });

  it("reads the setting and waits longer after each failure", () => {
    expect([undefined, "10", "0", "999", "x"].map((text) => interval(text) / MINUTE)).toEqual([5, 10, 1, 60, 5]);
    expect([1, 2, 3, 20].map((failures) => (retryAt(failures, now) - now) / MINUTE)).toEqual([1, 2, 4, 60]);
  });
});

describe("secrets", () => {
  it("takes a key or long random text, nothing simple", async () => {
    const key = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
    expect(await serverKey(` ${key}\n`)).toBe(key);
    const text = "k3Jd9sLq0PzXvB7mWn2RtYc5HgFa8UeTi4Oo6KlM1";
    expect(await serverKey(text)).toMatch(/^[A-Za-z0-9+/]{43}=$/);
    expect(await serverKey(text)).toBe(await serverKey(text));
    for (const bad of [undefined, "", "short", "a".repeat(60)]) expect(await serverKey(bad)).toBeNull();
    expect([goodPassword("correct horse"), goodPassword("short"), goodPassword("aaaaaaaaaaaaaaa"), goodPassword(undefined)]).toEqual([true, false, false, false]);
  });
});
