// How long the live connection waits before it tries again.

export interface BackoffOptions {
  readonly initialMs: number;
  readonly maxMs: number;
  /** 0–1: how much of each delay is random. */
  readonly jitter: number;
}

export const DEFAULT_BACKOFF: BackoffOptions = { initialMs: 1000, maxMs: 30_000, jitter: 0.2 };

/** The wait before reconnect attempt `attempt` (0-based): doubling, capped, minus some jitter. */
export function backoffDelay(attempt: number, opts: BackoffOptions, random: () => number): number {
  const base = Math.min(opts.maxMs, opts.initialMs * 2 ** Math.max(0, attempt));
  return Math.round(base * (1 - opts.jitter * random()));
}
