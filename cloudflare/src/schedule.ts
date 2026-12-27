export interface Plan {
  instant: boolean;
  /** Between two looks at the mail while asleep. */
  interval: number;
  /** When the server has to act next, by its last report. */
  due: number | null;
  /** The last request of a device. */
  used: number;
}

const SECOND = 1000;
const MINUTE = 60 * SECOND;

/** How long after a request the container stays, for the next one. */
export const QUIET = MINUTE;
/** Stopping and starting again takes about this long. */
export const NOT_WORTH_SLEEPING = 90 * SECOND;
/** In instant mode: how often to see that the container still runs. */
export const WATCH = 5 * MINUTE;

/** When to wake, for a container that sleeps. */
export function wakeAt(plan: Plan, now: number): number {
  const check = now + (plan.instant ? WATCH : plan.interval);
  if (plan.due === null) return check;
  // The server just tried what is overdue. It must not start and stop without
  // pause for something that can't be done.
  return Math.min(check, plan.due > now ? plan.due : now + MINUTE);
}

/** For one that runs: when to look at it again, or null to let it sleep now. */
export function stayUntil(plan: Plan, now: number): number | null {
  if (plan.instant) return now + WATCH;
  if (now - plan.used < QUIET) return plan.used + QUIET;
  if (plan.due !== null && plan.due > now && plan.due - now < NOT_WORTH_SLEEPING) return plan.due + 5 * SECOND;
  return null;
}

/** After failures: soon at first, then ever later. */
export function retryAt(failures: number, now: number): number {
  return now + Math.min(MINUTE * 2 ** Math.max(0, failures - 1), 60 * MINUTE);
}

export function interval(minutes: string | undefined): number {
  const number = Number(minutes ?? 5);
  return MINUTE * (Number.isFinite(number) ? Math.min(60, Math.max(1, number)) : 5);
}
