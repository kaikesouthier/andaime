// What the pages' buttons share: changes go to the controller with a toast for the outcome, the
// sample run refuses them politely, and the clusters to choose from in a dialog.

import { UnauthorizedError } from './api.ts';
import type { PageContext } from './page.ts';
import type { AgentRow, Overview } from './types.ts';

export const DEMO_OFF = 'Sample data: actions are off in the demo.';

function reason(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

/**
 * Sends a change and toasts the outcome; resolves to whether it went through. In the demo nothing
 * is sent.
 */
export async function act(ctx: PageContext, run: () => Promise<unknown>, done: string, failed: string): Promise<boolean> {
  if (ctx.demo) {
    ctx.toast(DEMO_OFF);
    return false;
  }
  try {
    await run();
    ctx.toast(done);
    return true;
  } catch (e) {
    if (!(e instanceof UnauthorizedError)) ctx.toast(`${failed}: ${reason(e)}`);
    return false;
  }
}

/**
 * A dialog's action: `run` resolves to the toast to show, and rejects on failure, so the dialog
 * stays open with the error. In the demo it only toasts that actions are off, closing the dialog.
 */
export async function dialogAct(ctx: PageContext, run: () => Promise<string>): Promise<void> {
  ctx.toast(ctx.demo ? DEMO_OFF : await run());
}

/** The clusters, as `[id, name]`: the overview's, or else those the agents belong to. */
export function clusterChoices(o: Overview | null, agents: readonly AgentRow[]): readonly (readonly [string, string])[] {
  if (o && o.clusters.length > 0) return o.clusters.map((c) => [c.id, c.name] as const);
  const seen = new Map<string, string>();
  for (const a of agents) if (a.cluster_id !== 'center' && !seen.has(a.cluster_id)) seen.set(a.cluster_id, a.cluster);
  return [...seen];
}
